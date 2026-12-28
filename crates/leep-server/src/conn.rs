//! Serving connections. `axum::serve` builds hyper's connection builder
//! without a timer, so hyper's header-read timeout is never armed, and it has
//! no idle timeout, no bound on a stalled body and no connection cap. This
//! module serves the router with all four.
//!
//! - A connection must deliver a complete request head within the header
//!   timeout of opening, and (HTTP/1.1) of finishing its previous request.
//! - A connection with no request in progress for the idle timeout is closed
//!   gracefully (HTTP/2 `GOAWAY`; HTTP/1.1 is already closed by the header
//!   timeout when that is shorter).
//! - A request body that delivers nothing for the body idle timeout fails;
//!   a response body the client reads nothing of for that long is dropped,
//!   which releases the permits it holds (ADR 0020, ADR 0060), and a socket
//!   whose writes make no progress for that long is closed.
//! - At most `max_connections` connections are served at once. A further one
//!   takes the slot of an idle connection, or waits, the rest behind it in
//!   the listen backlog.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::{header, Request, Response, StatusCode};
use axum::Router;
use http_body::{Frame, SizeHint};
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{mpsc, oneshot, watch, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::{sleep_until, timeout, Instant, Sleep};
use tower::ServiceExt;
use tower_http::timeout::TimeoutBody;

/// Default time a client has to send a complete request head.
pub const DEFAULT_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Default time a connection may sit with no request in progress.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Default time a request or response body may make no progress.
pub const DEFAULT_BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Default cap on connections served at once.
pub const DEFAULT_MAX_CONNECTIONS: usize = 10_000;

/// HTTP/2 keep-alive: a ping this often, and the connection closes when one
/// is not answered within [`H2_PING_TIMEOUT`].
const H2_PING_INTERVAL: Duration = Duration::from_secs(20);
const H2_PING_TIMEOUT: Duration = Duration::from_secs(20);

/// Responses of at most this many bytes, of known length, fit in the
/// buffers between server and client, so they are not watched.
const UNWATCHED_BODY_BYTES: u64 = 64 * 1024;

/// Connections the kernel is asked to hold for the server until it accepts
/// them. Each system lowers it to its own limit: `net.core.somaxconn` on
/// Linux (4096 since 5.4), `kern.ipc.somaxconn` on macOS (128 by default),
/// Winsock's own on Windows. Tokio asks for 128: with that many waiting, the
/// next caller's connect got no answer, and `leep` gives up on one after ten
/// seconds.
const LISTEN_BACKLOG: u32 = 65_535;

/// Listen on `addr` with room for the callers that wait at the cap.
pub fn bind(addr: SocketAddr) -> io::Result<TcpListener> {
    let socket = match addr {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    // As `TcpListener::bind` does: a restart need not wait out the old
    // connections. On Windows the option lets two servers share a port.
    #[cfg(not(windows))]
    socket.set_reuseaddr(true)?;
    socket.bind(addr)?;
    socket.listen(LISTEN_BACKLOG)
}

/// How connections are served. `None` turns a bound off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServeOptions {
    pub header_read_timeout: Option<Duration>,
    pub idle_timeout: Option<Duration>,
    pub body_idle_timeout: Option<Duration>,
    pub max_connections: Option<usize>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        ServeOptions {
            header_read_timeout: Some(DEFAULT_HEADER_READ_TIMEOUT),
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
            body_idle_timeout: Some(DEFAULT_BODY_IDLE_TIMEOUT),
            max_connections: Some(DEFAULT_MAX_CONNECTIONS),
        }
    }
}

/// Serve `app` on `listener` with `opts` until `shutdown` resolves, then
/// stop accepting, let connections finish their requests, and return.
pub async fn serve_with(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
    opts: ServeOptions,
) -> io::Result<()> {
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(opts.header_read_timeout)
        .keep_alive(true);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(Some(H2_PING_INTERVAL))
        .keep_alive_timeout(H2_PING_TIMEOUT);
    let builder = Arc::new(builder);
    let slots = opts.max_connections.map(|n| Arc::new(Semaphore::new(n)));
    let idlers = Arc::new(Idlers::default());
    let (stop_tx, stop_rx) = watch::channel(false);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);
    let mut shutdown = std::pin::pin!(shutdown);
    let mut at_cap = CapWarning::default();
    loop {
        // Accepted before it has a slot, so that an idle connection gives way
        // only when another is there to take its place.
        let (stream, addr) = tokio::select! {
            r = listener.accept() => match r {
                Ok(c) => c,
                Err(e) => {
                    accept_failed(e).await;
                    continue;
                }
            },
            _ = &mut shutdown => break,
        };
        let slot = match &slots {
            Some(s) => match s.clone().try_acquire_owned() {
                Ok(p) => Some(p),
                Err(_) => {
                    metrics::counter!("leep_connections_at_cap_total").increment(1);
                    if at_cap.due(Instant::now()) {
                        tracing::warn!(
                            max_connections = opts.max_connections.unwrap_or_default(),
                            "every connection slot is in use, so new connections wait for an \
                             idle one to close; raise --max-connections (and the open file limit) \
                             or put more servers behind the load balancer"
                        );
                    }
                    tokio::select! {
                        p = idlers.slot(s.clone()) => Some(p),
                        _ = &mut shutdown => break,
                    }
                }
            },
            None => None,
        };
        let _ = stream.set_nodelay(true);
        let conn = Connection {
            builder: builder.clone(),
            app: app.clone(),
            addr,
            opts,
            stop: stop_rx.clone(),
            idlers: slots.is_some().then(|| idlers.clone()),
            _done: done_tx.clone(),
        };
        tokio::spawn(async move {
            let asked = conn.run(stream).await;
            // The slot first: whoever asked for it takes the other for a no.
            drop(slot);
            drop(asked);
        });
    }
    drop(listener);
    let _ = stop_tx.send(true);
    drop(done_tx);
    // Every connection task holds a sender; `None` once they have all ended.
    let _ = done_rx.recv().await;
    Ok(())
}

/// Rate limit for the full-cap warning: a fleet pinned at the cap would
/// otherwise log once per accepted connection.
#[derive(Default)]
struct CapWarning {
    last: Option<Instant>,
}

impl CapWarning {
    const EVERY: Duration = Duration::from_secs(60);

    fn due(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|l| now.duration_since(l) < Self::EVERY)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// After a failed `accept`: errors about one connection are skipped; others
/// (out of file descriptors) are waited out briefly, as `axum::serve` does.
async fn accept_failed(e: io::Error) {
    use io::ErrorKind::*;
    if matches!(
        e.kind(),
        ConnectionRefused | ConnectionAborted | ConnectionReset
    ) {
        return;
    }
    tracing::error!(error = %e, "accepting a connection failed");
    tokio::time::sleep(Duration::from_secs(1)).await;
}

/// How long a connection must have been idle before it gives way to a new
/// one. Closing must not meet a request: a client pauses between two, and one
/// on a busy machine or a poor network connects long before its first arrives.
const GIVE_WAY_AFTER: Duration = Duration::from_secs(5);
/// How long the new one waits for the slot of the one it asked before it asks
/// the next. An idle HTTP/1.1 connection closes at once; an HTTP/2 one waits
/// for its peer, and must not hold up everyone who connects.
const ASK_NEXT_AFTER: Duration = Duration::from_millis(100);
/// How long a connection asked for its slot while bytes wait on its socket
/// stays out of the line, for the runtime to read them.
const READ_FIRST: Duration = Duration::from_millis(10);

/// Held by the connection asked for its slot until it has closed. Dropped
/// before, it says no; closed, nobody wants the slot any more.
type Asked = oneshot::Sender<()>;

/// Connections idle long enough to give way, in the order they do: those
/// without an answer that takes a token first, so that nobody holds slots by
/// opening connections, then the one idle the longest.
#[derive(Default)]
struct Idlers {
    line: Mutex<BTreeMap<Place, oneshot::Sender<Asked>>>,
    next: AtomicU64,
    joined: Notify,
}

/// Whether it is at work here, since when it is idle, and a number.
type Place = (bool, Instant, u64);

impl Idlers {
    /// The next slot to be free, asking one idle connection after another
    /// for theirs.
    async fn slot(&self, slots: Arc<Semaphore>) -> OwnedSemaphorePermit {
        let mut freed = std::pin::pin!(slots.acquire_owned());
        loop {
            let asked = self.ask();
            let no = async {
                match asked {
                    Some(kept) => drop(timeout(ASK_NEXT_AFTER, kept).await),
                    None => self.joined.notified().await,
                }
            };
            tokio::select! {
                biased;
                p = &mut freed => return p.expect("the semaphore is never closed"),
                _ = no => {}
            }
        }
    }

    /// Ask the first in line, if there is one; the receiver ends when it
    /// keeps its slot after all.
    fn ask(&self) -> Option<oneshot::Receiver<()>> {
        let mut line = self.line.lock().unwrap();
        while let Some((_, idle)) = line.pop_first() {
            let (tx, rx) = oneshot::channel();
            if idle.send(tx).is_ok() {
                return Some(rx);
            }
        }
        None
    }

    /// Wait in line until asked. Dropped, it leaves the line.
    async fn asked(&self, at_work: bool, idle_since: Instant) -> Asked {
        struct InLine<'a>(&'a Idlers, Place);
        impl Drop for InLine<'_> {
            fn drop(&mut self) {
                self.0.line.lock().unwrap().remove(&self.1);
            }
        }
        let place = (
            at_work,
            idle_since,
            self.next.fetch_add(1, Ordering::Relaxed),
        );
        let (tx, rx) = oneshot::channel();
        let _in_line = InLine(self, place);
        self.line.lock().unwrap().insert(place, tx);
        self.joined.notify_one();
        rx.await
            .expect("only the line drops it, once this has left")
    }
}

struct Connection {
    builder: Arc<auto::Builder<TokioExecutor>>,
    app: Router,
    addr: SocketAddr,
    opts: ServeOptions,
    stop: watch::Receiver<bool>,
    /// The line it waits in when idle; `None` without a cap.
    idlers: Option<Arc<Idlers>>,
    _done: mpsc::Sender<()>,
}

/// Requests of one connection, for its idle and first-request deadlines.
#[derive(Clone, Copy, Debug)]
struct Activity {
    in_flight: usize,
    started: u64,
    /// When `in_flight` last fell to zero (or the connection opened).
    idle_since: Instant,
    /// How long the last answer told the caller to stay away.
    away: Duration,
    /// Whether an answer was one that not everybody gets.
    at_work: bool,
}

/// Whether a request that starts so is answered without a token.
fn open_to_all(req: &Request<Incoming>) -> bool {
    let (method, path) = (req.method(), req.uri().path());
    crate::is_probe(method, path) || crate::is_public_auth(method, path)
}

/// Held by a request from its start until its response body is dropped.
struct InFlight(watch::Sender<Activity>);

impl InFlight {
    fn enter(tx: &watch::Sender<Activity>) -> InFlight {
        tx.send_modify(|a| {
            a.in_flight += 1;
            a.started += 1;
            a.away = Duration::ZERO;
        });
        InFlight(tx.clone())
    }

    /// Note how long `resp` tells the caller to stay away, with the half
    /// that clients add so as not to all return at once. Closing its
    /// connection in that time would meet its next request. And whether the
    /// caller is `at_work`: a request `open` to all does not show it, nor do
    /// the answers a caller gets without a token.
    fn answered(&self, resp: &Response<Body>, open: bool) {
        let anyones = matches!(
            resp.status(),
            StatusCode::UNAUTHORIZED | StatusCode::PAYLOAD_TOO_LARGE
        );
        if !open && !anyones {
            self.0.send_if_modified(|a| {
                a.at_work = true;
                false
            });
        }
        let after = resp.headers().get(header::RETRY_AFTER);
        if let Some(s) = after.and_then(|v| v.to_str().ok()?.parse().ok()) {
            let away = Duration::from_secs(s).saturating_mul(3) / 2;
            self.0.send_modify(|a| a.away = away);
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.send_modify(|a| {
            a.in_flight -= 1;
            if a.in_flight == 0 {
                a.idle_since = Instant::now();
            }
        });
    }
}

impl Connection {
    /// Serve it to its end; what to drop once its slot is free, if that was
    /// asked for.
    async fn run(self, stream: TcpStream) -> Option<Asked> {
        let Connection {
            builder,
            app,
            addr,
            opts,
            mut stop,
            idlers,
            _done,
        } = self;
        let (activity, mut watch_activity) = watch::channel(Activity {
            in_flight: 0,
            started: 0,
            idle_since: Instant::now(),
            away: Duration::ZERO,
            at_work: false,
        });
        let body_idle = opts.body_idle_timeout;
        let service = hyper::service::service_fn(move |req: Request<Incoming>| {
            let app = app.clone();
            let held = InFlight::enter(&activity);
            let open = open_to_all(&req);
            async move {
                let mut req = match body_idle {
                    Some(t) => req.map(|b| Body::new(TimeoutBody::new(t, b))),
                    None => req.map(Body::new),
                };
                // The peer address keys anonymous request limits (ADR 0020).
                req.extensions_mut().insert(ConnectInfo(addr));
                let resp = match app.oneshot(req).await {
                    Ok(r) => r,
                    Err(e) => match e {},
                };
                held.answered(&resp, open);
                Ok::<_, Infallible>(resp.map(|b| ServeBody::new(b, held, body_idle)))
            }
        });
        let stream = Arc::new(Mutex::new(stream));
        let io = TokioIo::new(StallIo::new(stream.clone(), body_idle));
        let conn = builder.serve_connection(io, service);
        let mut conn = std::pin::pin!(conn);
        let mut closing = false;
        let mut asked = None;
        loop {
            tokio::select! {
                // The connection first: what it has just read is no idleness.
                biased;
                r = conn.as_mut() => {
                    if let Err(e) = r {
                        tracing::debug!(peer = %addr, error = %e, "connection ended");
                    }
                    return asked;
                }
                _ = stop.wait_for(|s| *s), if !closing => {
                    closing = true;
                    conn.as_mut().graceful_shutdown();
                }
                why = idle_deadline(&mut watch_activity, opts, idlers.as_deref(), &stream), if !closing => {
                    let silent = watch_activity.borrow().started == 0;
                    if let Idle::GaveWay(a) = why {
                        metrics::counter!("leep_connections_gave_way_total").increment(1);
                        asked = Some(a);
                    }
                    if silent {
                        // No request head in time: nothing to answer.
                        tracing::debug!(peer = %addr, "closing a connection that sent no request in time");
                        return asked;
                    }
                    closing = true;
                    conn.as_mut().graceful_shutdown();
                }
            }
        }
    }
}

/// Whether bytes the client sent wait on the socket. The kernel is asked:
/// the runtime learns of them only when it next polls for events.
fn unread(stream: &Mutex<TcpStream>) -> bool {
    let stream = lock(stream);
    let mut byte = [std::mem::MaybeUninit::uninit()];
    socket2::SockRef::from(&*stream)
        .peek(&mut byte)
        .is_ok_and(|n| n > 0)
}

/// Why a connection without a request in progress is closed.
enum Idle {
    /// Its header timeout, before a first request, or its idle timeout.
    TooLong,
    /// Every slot was in use and a new connection asked for this one.
    GaveWay(Asked),
}

/// Resolves when the connection has had no request in progress for too
/// long: the header timeout when it never started one, else the idle
/// timeout, or a while when its slot is asked for. Never resolves while a
/// request is in progress or when the bound that applies is off.
async fn idle_deadline(
    rx: &mut watch::Receiver<Activity>,
    opts: ServeOptions,
    idlers: Option<&Idlers>,
    stream: &Mutex<TcpStream>,
) -> Idle {
    loop {
        let a = *rx.borrow_and_update();
        if a.in_flight > 0 {
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
            continue;
        }
        let limit = if a.started > 0 {
            opts.idle_timeout
        } else {
            opts.header_read_timeout
        };
        let too_long = async {
            match limit {
                Some(l) => sleep_until(a.idle_since + l).await,
                None => std::future::pending().await,
            }
        };
        let give_way = async {
            let Some(idlers) = idlers else {
                return std::future::pending().await;
            };
            let after = GIVE_WAY_AFTER.saturating_add(a.away);
            tokio::time::sleep(after.saturating_sub(a.idle_since.elapsed())).await;
            loop {
                let asked = idlers.asked(a.at_work, a.idle_since).await;
                // On a busy server the next request may be here and not read
                // yet: with thousands of sockets ready the runtime takes a
                // while to come to this one. Reading it ends this wait.
                if unread(stream) {
                    drop(asked);
                    tokio::time::sleep(READ_FIRST).await;
                } else if !asked.is_closed() {
                    return asked;
                }
            }
        };
        tokio::select! {
            biased;
            r = rx.changed() => if r.is_err() { std::future::pending::<()>().await },
            _ = too_long => return Idle::TooLong,
            asked = give_way => return Idle::GaveWay(asked),
        }
    }
}

/// A socket whose writes fail with `TimedOut` once they have been pending,
/// with no byte accepted, for `timeout`: a client that stops reading cannot
/// hold its connection, and the response it holds, forever.
struct StallIo {
    /// Shared with [`unread`], on the same task: never contended.
    inner: Arc<Mutex<TcpStream>>,
    timeout: Option<Duration>,
    stalled: Option<Pin<Box<Sleep>>>,
}

/// Nothing that holds one of these locks can leave it half changed.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl StallIo {
    fn new(inner: Arc<Mutex<TcpStream>>, timeout: Option<Duration>) -> Self {
        StallIo {
            inner,
            timeout,
            stalled: None,
        }
    }

    /// After a write returned `Pending`: start the stall clock, or fail once
    /// it has run out.
    fn pending<T>(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<T>> {
        let Some(timeout) = self.timeout else {
            return Poll::Pending;
        };
        let sleep = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        if sleep.as_mut().poll(cx).is_ready() {
            self.stalled = None;
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client read nothing for the body idle timeout",
            )));
        }
        Poll::Pending
    }

    fn progressed<T>(
        &mut self,
        r: Poll<io::Result<T>>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<T>> {
        match r {
            Poll::Pending => self.pending(cx),
            ready => {
                self.stalled = None;
                ready
            }
        }
    }
}

impl AsyncRead for StallIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *lock(&self.inner)).poll_read(cx, buf)
    }
}

impl AsyncWrite for StallIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut *lock(&self.inner)).poll_write(cx, buf);
        self.progressed(r, cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut *lock(&self.inner)).poll_write_vectored(cx, bufs);
        self.progressed(r, cx)
    }

    fn is_write_vectored(&self) -> bool {
        lock(&self.inner).is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let r = Pin::new(&mut *lock(&self.inner)).poll_flush(cx);
        self.progressed(r, cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let r = Pin::new(&mut *lock(&self.inner)).poll_shutdown(cx);
        self.progressed(r, cx)
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A response body as served: it keeps its request in flight until dropped
/// and, unless it is small, is dropped by a watchdog once the client has
/// read nothing of it for the body idle timeout. Dropping it drops whatever
/// the inner body holds, such as a read-class permit or a token's
/// concurrency slot. HTTP/2 needs this on top of [`StallIo`]: a stream
/// whose flow-control window is used up stalls without stalling the socket.
pub(crate) struct ServeBody {
    inner: Inner,
    _held: InFlight,
}

enum Inner {
    Plain(Body),
    Watched(Arc<Watched>),
}

struct Watched(Mutex<WatchState>);

struct WatchState {
    /// `None` once finished or cut.
    body: Option<Body>,
    /// Set when the last poll returned a frame: from then on the body waits
    /// for the client. Cleared while the body itself is not ready.
    waiting_since: Option<Instant>,
    /// Cut by the watchdog; the next poll reports it.
    cut: bool,
}

impl Watched {
    fn lock(&self) -> MutexGuard<'_, WatchState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl ServeBody {
    fn new(body: Body, held: InFlight, idle: Option<Duration>) -> Self {
        let small = http_body::Body::size_hint(&body)
            .exact()
            .is_some_and(|n| n <= UNWATCHED_BODY_BYTES);
        let inner = match idle {
            Some(idle) if !small && !http_body::Body::is_end_stream(&body) => {
                let watched = Arc::new(Watched(Mutex::new(WatchState {
                    body: Some(body),
                    waiting_since: Some(Instant::now()),
                    cut: false,
                })));
                tokio::spawn(watchdog(Arc::downgrade(&watched), idle));
                Inner::Watched(watched)
            }
            _ => Inner::Plain(body),
        };
        ServeBody { inner, _held: held }
    }
}

/// Drops the body of `watched` once it has waited `idle` for the client.
async fn watchdog(watched: Weak<Watched>, idle: Duration) {
    loop {
        let deadline = {
            let Some(w) = watched.upgrade() else { return };
            let s = w.lock();
            if s.body.is_none() {
                return;
            }
            s.waiting_since.unwrap_or_else(Instant::now) + idle
        };
        sleep_until(deadline).await;
        let Some(w) = watched.upgrade() else { return };
        let mut s = w.lock();
        if s.waiting_since.is_some_and(|t| t.elapsed() >= idle) {
            let body = s.body.take();
            s.cut = true;
            drop(s);
            drop(body);
            metrics::counter!("leep_http_response_body_idle_total").increment(1);
            tracing::debug!("dropped a response the client stopped reading");
            return;
        }
    }
}

#[derive(Debug)]
struct IdleCut;

impl std::fmt::Display for IdleCut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the client read nothing of the response for the body idle timeout")
    }
}

impl std::error::Error for IdleCut {}

impl http_body::Body for ServeBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        let w = match &mut this.inner {
            Inner::Plain(b) => return Pin::new(b).poll_frame(cx).map_err(Into::into),
            Inner::Watched(w) => w,
        };
        let mut s = w.lock();
        let Some(body) = s.body.as_mut() else {
            if std::mem::take(&mut s.cut) {
                return Poll::Ready(Some(Err(Box::new(IdleCut))));
            }
            return Poll::Ready(None);
        };
        match Pin::new(body).poll_frame(cx) {
            Poll::Ready(Some(r)) => {
                s.waiting_since = Some(Instant::now());
                Poll::Ready(Some(r.map_err(Into::into)))
            }
            Poll::Ready(None) => {
                s.body = None;
                Poll::Ready(None)
            }
            Poll::Pending => {
                s.waiting_since = None;
                Poll::Pending
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.inner {
            Inner::Plain(b) => b.is_end_stream(),
            Inner::Watched(w) => {
                let s = w.lock();
                s.body.as_ref().map_or(!s.cut, |b| b.is_end_stream())
            }
        }
    }

    fn size_hint(&self) -> SizeHint {
        match &self.inner {
            Inner::Plain(b) => b.size_hint(),
            Inner::Watched(w) => w
                .lock()
                .body
                .as_ref()
                .map_or_else(SizeHint::default, |b| b.size_hint()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    /// A server pinned at the cap warns once a minute, not per connection.
    #[test]
    fn the_cap_warning_is_said_once_a_minute() {
        let mut w = CapWarning::default();
        let t0 = Instant::now();
        assert!(w.due(t0));
        assert!(!w.due(t0 + Duration::from_secs(1)));
        assert!(!w.due(t0 + Duration::from_secs(59)));
        assert!(w.due(t0 + Duration::from_secs(60)));
        assert!(!w.due(t0 + Duration::from_secs(61)));
    }

    /// A request that has arrived keeps its connection, although the runtime
    /// has not come to read it: on a crowded server that takes a while.
    #[tokio::test]
    async fn a_connection_with_a_request_unread_does_not_give_way() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let stream = Mutex::new(listener.accept().await.unwrap().0);
        let idlers = Idlers::default();
        let (_activity, mut watch) = watch::channel(Activity {
            in_flight: 0,
            started: 0,
            idle_since: Instant::now() - GIVE_WAY_AFTER,
            away: Duration::ZERO,
            at_work: false,
        });
        client.write_all(b"GET").await.unwrap();
        while !unread(&stream) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        let opts = ServeOptions::default();
        let mut idle = std::pin::pin!(idle_deadline(&mut watch, opts, Some(&idlers), &stream));
        let ask = || async {
            loop {
                match idlers.ask() {
                    Some(kept) => return kept.await,
                    None => tokio::time::sleep(Duration::from_millis(1)).await,
                }
            }
        };
        tokio::select! {
            _ = &mut idle => panic!("closed with a request on its socket"),
            no = ask() => assert!(no.is_err()),
        }
        while lock(&stream).try_read(&mut [0; 3]).is_err() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::select! {
            why = &mut idle => assert!(matches!(why, Idle::GaveWay(_))),
            _ = ask() => panic!("kept its slot with nothing to read"),
        }
    }
}

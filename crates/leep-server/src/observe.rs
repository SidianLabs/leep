//! Request logging and HTTP metrics. Both key on the matched route template
//! (`/v1/blobs/{hash}`), never the raw path, so label values stay bounded.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{MatchedPath, Request};
use axum::http::{header, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use leep_core::api::{valid_request_id, REQUEST_ID_HEADER};
use tower_http::trace::TraceLayer;
use tracing::Span;

const UNMATCHED: &str = "unmatched";

/// Largest error body [`request_id`] adds the id to; error bodies are a few
/// hundred bytes, so a larger one is left as it is.
const MAX_ERROR_BODY: u64 = 64 * 1024;

/// The id of the request being served ([`REQUEST_ID_HEADER`]), set by
/// [`request_id`] for the log span and handlers.
#[derive(Clone, Debug)]
pub struct RequestId(pub String);

fn new_request_id() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("the OS random source is available");
    hex::encode(b)
}

/// Axum middleware naming every request: the client's `X-Request-Id` when
/// [`valid_request_id`] accepts it, else a new random one. The id is put on
/// the request (header and [`RequestId`]), echoed in the response header, and
/// added as `request_id` to JSON error bodies. Layer it outermost.
pub async fn request_id(mut req: Request, next: Next) -> Response {
    let id = req
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| valid_request_id(v))
        .map_or_else(new_request_id, str::to_string);
    // Printable ASCII, so always a valid header value.
    let value = HeaderValue::from_str(&id).expect("request ids are header-safe ASCII");
    req.headers_mut().insert(REQUEST_ID_HEADER, value.clone());
    req.extensions_mut().insert(RequestId(id.clone()));
    let resp = next.run(req).await;
    let mut resp = with_request_id(resp, &id).await;
    resp.headers_mut().insert(REQUEST_ID_HEADER, value);
    resp
}

/// `resp` with `request_id` in its body when it is a JSON error object
/// without one (a body relayed from a peer already has it). A body over
/// [`MAX_ERROR_BODY`] is passed on unread past that point. A rewritten body
/// is re-serialized, so its keys come out in alphabetical order; JSON key
/// order carries no meaning, and no test should compare error bytes.
async fn with_request_id(resp: Response, id: &str) -> Response {
    let status = resp.status();
    if !(status.is_client_error() || status.is_server_error()) || !crate::errors::is_json(&resp) {
        return resp;
    }
    let (mut parts, mut body) = resp.into_parts();
    let mut buf = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            parts.headers.remove(header::CONTENT_LENGTH);
            return Response::from_parts(parts, Body::empty());
        };
        let Ok(data) = frame.into_data() else {
            continue;
        };
        buf.extend_from_slice(&data);
        if buf.len() as u64 > MAX_ERROR_BODY {
            let head = futures_util::stream::once(async move {
                Ok::<_, axum::Error>(axum::body::Bytes::from(buf))
            });
            let rest = head.chain(body.into_data_stream());
            return Response::from_parts(parts, Body::from_stream(rest));
        }
    }
    let mut v: serde_json::Value = match serde_json::from_slice(&buf) {
        Ok(v) => v,
        Err(_) => return Response::from_parts(parts, Body::from(buf)),
    };
    match v.as_object_mut() {
        Some(o) if o.contains_key("error") && !o.contains_key("request_id") => {
            o.insert("request_id".into(), id.into());
        }
        _ => return Response::from_parts(parts, Body::from(buf)),
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    let out = serde_json::to_vec(&v).unwrap_or(buf);
    Response::from_parts(parts, Body::from(out))
}

fn request_id_of(req: &Request) -> &str {
    req.extensions()
        .get::<RequestId>()
        .map_or("-", |r| r.0.as_str())
}

fn route_of(req: &Request) -> String {
    req.extensions()
        .get::<MatchedPath>()
        .map_or_else(|| UNMATCHED.to_string(), |m| m.as_str().to_string())
}

/// Clients choose the method string, so anything unknown shares one label.
fn method_label(m: &Method) -> &'static str {
    match *m {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        Method::PATCH => "PATCH",
        _ => "other",
    }
}

/// Count and time every request. Latency is measured until the response head
/// is ready, not until the body has been streamed.
pub async fn track_metrics(req: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = method_label(req.method());
    let route = route_of(&req);
    let resp = next.run(req).await;
    let status = resp.status().as_u16().to_string();
    metrics::counter!("leep_http_requests_total", "method" => method, "route" => route.clone(), "status" => status)
        .increment(1);
    metrics::histogram!("leep_http_request_duration_seconds", "method" => method, "route" => route)
        .record(started.elapsed().as_secs_f64());
    resp
}

/// One INFO line per request. Headers are never logged, so bearer tokens
/// cannot leak through here.
#[allow(clippy::type_complexity)]
pub fn trace_layer() -> TraceLayer<
    tower_http::classify::SharedClassifier<tower_http::classify::ServerErrorsAsFailures>,
    impl Fn(&Request) -> Span + Clone,
    (),
    impl Fn(&Response, Duration, &Span) + Clone,
    (),
    (),
    (),
> {
    TraceLayer::new_for_http()
        .make_span_with(|req: &Request| {
            tracing::info_span!(
                "request",
                method = %req.method(),
                route = %route_of(req),
                // Debug quotes it: a log line shows where the id ends.
                request_id = ?request_id_of(req),
                status = tracing::field::Empty,
                latency_ms = tracing::field::Empty,
            )
        })
        .on_request(())
        .on_body_chunk(())
        .on_eos(())
        .on_failure(())
        .on_response(|resp: &Response, latency: Duration, span: &Span| {
            let status = resp.status().as_u16();
            let latency_ms = latency.as_secs_f64() * 1000.0;
            span.record("status", status);
            span.record("latency_ms", latency_ms);
            tracing::info!(status, latency_ms, "request completed");
        })
}

/// Set `leep_build_info{version,source}` to 1. `source` is the build's
/// `LEEP_BUILD_SOURCE` label, or `unknown`, so a hot-patched server shows up
/// even when its version did not move.
pub fn record_build_info() {
    metrics::gauge!(
        "leep_build_info",
        "version" => env!("CARGO_PKG_VERSION"),
        "source" => leep_core::build_source!()
    )
    .set(1.0);
}

/// How often the memory gauges are set and malloc is looked at.
const MEMORY_INTERVAL: Duration = Duration::from_secs(10);

/// Says that the process's Rust heap is jemalloc's: the server binary's
/// global allocator (ADR 0159). Other binaries that link this library, its
/// tests among them, keep the system's malloc, and the figures leave
/// jemalloc out.
#[cfg(target_os = "linux")]
pub fn heap_is_jemalloc() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    malloc::jemalloc::IN_USE.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// For the life of the process: set the gauges of what each derive cache
/// holds against its limit and of what malloc holds, and give freed memory
/// back to the kernel once more than `trim_over` bytes of it are resident
/// (0: never). A resident size alone cannot tell a cache filling up from a
/// leak, nor either from freed memory malloc keeps.
pub fn spawn_memory_upkeep(repo: leep_derive::Repo, trim_over: u64) {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    malloc::describe();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(MEMORY_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            record_caches(&repo);
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            let _ = tokio::task::spawn_blocking(move || malloc::upkeep(trim_over)).await;
            #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
            let _ = trim_over;
        }
    });
}

/// When something last ran and how long it took.
#[derive(Clone, Copy, Debug)]
pub struct Ran {
    /// From when it ended until now.
    pub ago: Duration,
    pub took: Duration,
}

/// What a reader of a stall needs next about memory. Each is `None` where it
/// cannot be read: malloc's figures and the resident size are known on
/// Linux with glibc only.
#[derive(Clone, Copy, Debug, Default)]
pub struct MemoryFigures {
    /// Resident bytes of the process.
    pub resident: Option<u64>,
    /// What malloc has handed out.
    pub malloc_used: Option<u64>,
    /// What malloc holds freed.
    pub malloc_free: Option<u64>,
    /// The last `malloc_trim`.
    pub last_trim: Option<Ran>,
    /// The last `mallinfo2` before this one.
    pub last_info: Option<Ran>,
}

/// The figures now. Calls `mallinfo2`, which walks malloc's arenas under
/// their locks: call it off the async workers.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn memory_figures() -> MemoryFigures {
    let last_info = malloc::LAST_INFO.get();
    let (used, free) = malloc::info();
    MemoryFigures {
        resident: malloc::resident(),
        malloc_used: Some(used),
        malloc_free: Some(free),
        last_trim: malloc::LAST_TRIM.get(),
        last_info,
    }
}

/// Elsewhere none of the figures is known.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn memory_figures() -> MemoryFigures {
    MemoryFigures::default()
}

fn record_caches(repo: &leep_derive::Repo) {
    for u in repo.cache_usage() {
        metrics::gauge!("leep_derive_cache_bytes", "cache" => u.cache).set(u.bytes as f64);
        metrics::gauge!("leep_derive_cache_entries", "cache" => u.cache).set(u.entries as f64);
        metrics::gauge!("leep_derive_cache_limit_bytes", "cache" => u.cache)
            .set(u.limit_bytes as f64);
    }
}

/// glibc keeps freed memory in its arenas for reuse and returns only what
/// lies at their ends. A repack, a derived segment pass or a burst of
/// requests frees many small objects in between, and the pages stayed
/// resident for good: after 45 minutes of a soak, 383 of 874 MiB.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod malloc {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    use super::Ran;

    pub(super) fn describe() {
        metrics::counter!("leep_malloc_trims_total").increment(0);
    }

    /// When a call last ended, and how long it took, for a stall's report.
    pub(super) struct Stamp {
        /// Nanoseconds from [`epoch`] to its end, plus one; 0 is never.
        end: AtomicU64,
        took: AtomicU64,
    }

    fn epoch() -> Instant {
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        *EPOCH.get_or_init(Instant::now)
    }

    fn nanos(d: Duration) -> u64 {
        u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
    }

    impl Stamp {
        const fn new() -> Self {
            Stamp {
                end: AtomicU64::new(0),
                took: AtomicU64::new(0),
            }
        }

        /// Times `f`, and records the time in `histogram`.
        fn time<T>(&self, histogram: &'static str, f: impl FnOnce() -> T) -> T {
            let epoch = epoch();
            let t0 = Instant::now();
            let out = f();
            let end = Instant::now();
            let took = end - t0;
            metrics::histogram!(histogram).record(took.as_secs_f64());
            self.took.store(nanos(took), Ordering::Relaxed);
            self.end
                .store(nanos(end - epoch).saturating_add(1), Ordering::Relaxed);
            out
        }

        pub(super) fn get(&self) -> Option<Ran> {
            let end = self.end.load(Ordering::Relaxed).checked_sub(1)?;
            let since = nanos(epoch().elapsed());
            Some(Ran {
                ago: Duration::from_nanos(since.saturating_sub(end)),
                took: Duration::from_nanos(self.took.load(Ordering::Relaxed)),
            })
        }
    }

    pub(super) static LAST_TRIM: Stamp = Stamp::new();
    pub(super) static LAST_INFO: Stamp = Stamp::new();

    /// The server's Rust heap: jemalloc, beside glibc's malloc, which the C
    /// code it links still uses.
    pub(super) mod jemalloc {
        use std::ffi::{c_void, CStr};
        use std::sync::atomic::{AtomicBool, Ordering};

        use tikv_jemalloc_sys::mallctl;

        pub(in super::super) static IN_USE: AtomicBool = AtomicBool::new(false);

        /// Without a figure leep_malloc_bytes shows glibc's bytes alone, so
        /// say so, once a process.
        fn failed(name: &CStr) {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    statistic = %name.to_string_lossy(),
                    "could not read a jemalloc statistic: leep_malloc_bytes shows glibc's malloc alone"
                );
            }
        }

        /// A `size_t` statistic.
        fn read(name: &CStr) -> Option<u64> {
            let mut v: usize = 0;
            let mut len = std::mem::size_of::<usize>();
            // SAFETY: each name read here is a size_t, written into one.
            let rc = unsafe {
                mallctl(
                    name.as_ptr(),
                    (&raw mut v).cast::<c_void>(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if rc != 0 {
                failed(name);
                return None;
            }
            Some(v as u64)
        }

        /// What jemalloc has handed out, and what it holds freed: the
        /// unused part of its pages in use, and its dirty and muzzy pages,
        /// which it gives back as they age. None if the heap is not its.
        pub(in super::super) fn figures() -> Option<(u64, u64)> {
            IN_USE.load(Ordering::Relaxed).then(figures_now)?
        }

        pub(super) fn figures_now() -> Option<(u64, u64)> {
            let mut epoch: u64 = 1;
            let mut len = std::mem::size_of::<u64>();
            // SAFETY: writing the epoch, a u64, refreshes the statistics.
            let rc = unsafe {
                mallctl(
                    c"epoch".as_ptr(),
                    (&raw mut epoch).cast::<c_void>(),
                    &mut len,
                    (&raw mut epoch).cast::<c_void>(),
                    std::mem::size_of::<u64>(),
                )
            };
            if rc != 0 {
                failed(c"epoch");
                return None;
            }
            let allocated = read(c"stats.allocated")?;
            let active = read(c"stats.active")?;
            let page = read(c"arenas.page")?;
            let dirty = read(c"stats.arenas.4096.pdirty")?;
            let muzzy = read(c"stats.arenas.4096.pmuzzy")?;
            let free = active.saturating_sub(allocated) + (dirty + muzzy) * page;
            Some((allocated, free))
        }

        /// Give every arena's dirty and muzzy pages back to the kernel.
        pub(super) fn purge() {
            if IN_USE.load(Ordering::Relaxed) {
                purge_now();
            }
        }

        pub(super) fn purge_now() {
            // SAFETY: 4096 is every arena; the command takes no argument.
            unsafe {
                mallctl(
                    c"arena.4096.purge".as_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                );
            }
        }
    }

    /// What the last trim could not give back: pages that hold a live object
    /// stay, and so do thread stacks and the allocator's own. The next trim
    /// waits until `trim_over` more is free, so a process whose remainder
    /// is large does not trim every round for nothing.
    static KEPT: AtomicU64 = AtomicU64::new(0);

    pub(super) fn upkeep(trim_over: u64) {
        let used = record();
        let Some(resident) = resident_anon() else {
            return;
        };
        let spare = resident.saturating_sub(used);
        let kept = KEPT.fetch_min(spare, Ordering::Relaxed).min(spare);
        if trim_over == 0 || spare <= kept + trim_over {
            return;
        }
        LAST_TRIM.time("leep_malloc_trim_seconds", || {
            jemalloc::purge();
            // SAFETY: returns free pages to the kernel; no memory in use moves.
            unsafe { libc::malloc_trim(0) }
        });
        metrics::counter!("leep_malloc_trims_total").increment(1);
        if let Some(after) = resident_anon() {
            KEPT.store(after.saturating_sub(used), Ordering::Relaxed);
        }
    }

    /// Set the gauges; returns the bytes in use.
    fn record() -> u64 {
        let (used, free) = info();
        metrics::gauge!("leep_malloc_bytes", "state" => "used").set(used as f64);
        metrics::gauge!("leep_malloc_bytes", "state" => "free").set(free as f64);
        used
    }

    /// Bytes malloc has handed out and holds freed, timed: `mallinfo2`
    /// walks every arena under its lock, and allocation waits meanwhile.
    pub(super) fn info() -> (u64, u64) {
        LAST_INFO.time("leep_malloc_info_seconds", || {
            // SAFETY: takes no argument and returns a struct by value.
            let m = unsafe { libc::mallinfo2() };
            // Mapped chunks are counted apart from the arenas, and all are
            // in use. Free counts trimmed pages too: they are free, though
            // not resident.
            let (used, free) = ((m.uordblks + m.hblkhd) as u64, m.fordblks as u64);
            let (je_used, je_free) = jemalloc::figures().unwrap_or_default();
            (used + je_used, free + je_free)
        })
    }

    /// Resident bytes of the process.
    pub(super) fn resident() -> Option<u64> {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages = statm.split(' ').nth(1)?.parse::<u64>().ok()?;
        // SAFETY: reads a constant of the system.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Some(pages * u64::try_from(page).ok()?)
    }

    /// Resident bytes of this process that are no file's.
    fn resident_anon() -> Option<u64> {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let mut pages = statm.split(' ').skip(1).map(|v| v.parse::<u64>().ok());
        let (resident, shared) = (pages.next()??, pages.next()??);
        // SAFETY: reads a constant of the system.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Some(resident.saturating_sub(shared) * u64::try_from(page).ok()?)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// jemalloc's figures follow what is allocated with it here, though
        /// this test binary's heap is glibc's, and a purge gives its freed
        /// pages back.
        #[test]
        fn jemalloc_figures_follow_its_heap() {
            use std::alloc::{GlobalAlloc, Layout};
            let je = tikv_jemallocator::Jemalloc;
            let layout = Layout::from_size_align(64 * 1024, 16).unwrap();
            let (used0, _) = jemalloc::figures_now().unwrap();
            // SAFETY: `layout` has a non-zero size.
            let blocks: Vec<*mut u8> = (0..1024).map(|_| unsafe { je.alloc(layout) }).collect();
            assert!(blocks.iter().all(|p| !p.is_null()));
            let (used1, _) = jemalloc::figures_now().unwrap();
            assert!(used1 >= used0 + (64 << 20), "{used0} then {used1}");
            for p in blocks {
                // SAFETY: allocated above with `layout`, freed once.
                unsafe { je.dealloc(p, layout) };
            }
            let (used2, free2) = jemalloc::figures_now().unwrap();
            assert!(used2 + (60 << 20) < used1, "{used1} then {used2}");
            // Its decay may give some of the freed pages back meanwhile.
            assert!(free2 >= 32 << 20, "{free2} free after freeing");
            jemalloc::purge_now();
            let (_, free3) = jemalloc::figures_now().unwrap();
            assert!(free3 + (32 << 20) <= free2, "{free2} then {free3} free");
        }

        #[test]
        fn freed_memory_between_live_objects_is_given_back() {
            const N: usize = 64 * 1024;
            let mut kept: Vec<Option<Vec<u8>>> = (0..N).map(|_| Some(vec![1u8; 4000])).collect();
            // Every sixteenth stays, so no arena's end is free.
            for (i, v) in kept.iter_mut().enumerate() {
                if i % 16 != 0 {
                    *v = None;
                }
            }
            let before = resident_anon().unwrap();
            KEPT.store(0, Ordering::Relaxed);
            upkeep(0);
            assert!(resident_anon().unwrap() + (16 << 20) > before, "0 is off");
            upkeep(32 << 20);
            let after = resident_anon().unwrap();
            assert!(
                after + (128 << 20) < before,
                "{before} bytes resident before, {after} after"
            );
            assert!(kept.iter().flatten().all(|v| v.iter().all(|&b| b == 1)));
        }
    }
}

/// App for the separate metrics listener: `GET /metrics` serves whatever
/// `render` returns in Prometheus text format. No auth, so bind it privately.
pub fn metrics_app(render: impl Fn() -> String + Clone + Send + Sync + 'static) -> Router {
    Router::new().route(
        "/metrics",
        get(move || {
            let body = render();
            async move {
                (
                    [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
                    body,
                )
                    .into_response()
            }
        }),
    )
}

/// `metrics` with the health checks of the server's own `app`. This listener
/// outlives the main one, so once `stopping` is set it says "not ready": a
/// balancer that asks here must send nobody to a port that is closing.
pub fn with_health_checks(metrics: Router, app: Router, stopping: Arc<AtomicBool>) -> Router {
    let health = app.clone();
    metrics
        .route(
            "/v1/health",
            get(move |req: Request| tower::ServiceExt::oneshot(health, req)),
        )
        .route(
            "/v1/ready",
            get(move |req: Request| async move {
                if stopping.load(Ordering::Relaxed) {
                    return crate::not_ready_stopping();
                }
                tower::ServiceExt::oneshot(app, req).await.into_response()
            }),
        )
}

#[cfg(test)]
mod metrics_app_tests {
    use super::*;

    #[tokio::test]
    async fn the_metrics_listener_answers_the_health_checks_until_the_server_stops() {
        let repo = leep_derive::Repo::new(
            Arc::new(leep_core::memory::MemoryBlobStore::new()),
            Arc::new(leep_core::memory::MemoryMetaStore::new()),
        );
        let metrics = metrics_app(|| "up 1\n".to_string());
        let stopping = Arc::new(AtomicBool::new(false));
        let app = with_health_checks(metrics, crate::router(repo), stopping.clone());
        for (stops, ready) in [(false, 200), (true, 503)] {
            stopping.store(stops, Ordering::Relaxed);
            for (path, status) in [
                ("/metrics", 200),
                ("/v1/health", 200),
                ("/v1/ready", ready),
                // Nothing else of the server is served here.
                ("/v1/refs", 404),
            ] {
                let req = Request::get(path).body(Body::empty()).unwrap();
                let got = tower::ServiceExt::oneshot(app.clone(), req).await.unwrap();
                assert_eq!(got.status(), status, "{path}, stopping: {stops}");
            }
        }
    }
}

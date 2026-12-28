//! Connection bounds of `leep_server::conn::serve_with`, over real sockets:
//! the header-read timeout, and the body idle timeout that frees what a
//! response holds when its client stops reading. Timeouts are short here.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::http::{header, Method, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use http_body_util::BodyExt;
use leep_core::api::{CasRefRequest, CreateChangesetResponse};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId};
use leep_derive::Repo;
use leep_server::auth::{hash_token, Auth};
use leep_server::conn::ServeOptions;
use leep_server::limits::{Defaults, Limiter};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::Semaphore;
use tower::ServiceExt;

const TOKEN: &str = "connections-test-token";

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

fn opts(header: Duration, body_idle: Duration) -> ServeOptions {
    ServeOptions {
        header_read_timeout: Some(header),
        idle_timeout: Some(Duration::from_secs(60)),
        body_idle_timeout: Some(body_idle),
        max_connections: Some(64),
    }
}

async fn start(app: Router, opts: ServeOptions) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(leep_server::conn::serve_with(
        listener,
        app,
        std::future::pending(),
        opts,
    ));
    addr
}

/// Reads until the server closes the connection; how long that took.
async fn until_closed(mut s: TcpStream, limit: Duration) -> Duration {
    let started = Instant::now();
    let mut buf = [0u8; 4096];
    let read = async {
        loop {
            match s.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    };
    tokio::time::timeout(limit, read)
        .await
        .expect("the server kept the connection open");
    started.elapsed()
}

#[tokio::test]
async fn a_partial_request_head_is_closed_after_the_header_timeout() {
    let header = Duration::from_millis(300);
    let addr = start(
        leep_server::router(repo()),
        opts(header, Duration::from_secs(30)),
    )
    .await;

    // Half a head, then nothing.
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(b"GET /v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\n")
        .await
        .unwrap();
    let took = until_closed(s, Duration::from_secs(10)).await;
    assert!(took >= header - Duration::from_millis(50), "{took:?}");

    // Not a byte: the protocol is not even known yet.
    let s = TcpStream::connect(addr).await.unwrap();
    let took = until_closed(s, Duration::from_secs(10)).await;
    assert!(took >= header - Duration::from_millis(50), "{took:?}");

    // A complete request is answered as before.
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(b"GET /v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    assert!(out.starts_with(b"HTTP/1.1 200"), "{out:?}");
}

#[tokio::test]
async fn a_request_body_that_stops_is_cut_off_after_the_body_idle_timeout() {
    let idle = Duration::from_millis(300);
    let addr = start(
        leep_server::router(repo()),
        opts(Duration::from_secs(30), idle),
    )
    .await;
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(
        b"POST /v1/changesets HTTP/1.1\r\nHost: 127.0.0.1\r\n\
          Content-Type: application/json\r\nContent-Length: 1000\r\n\r\n{\"parents\"",
    )
    .await
    .unwrap();
    let took = until_closed(s, Duration::from_secs(10)).await;
    assert!(took >= idle - Duration::from_millis(50), "{took:?}");
}

/// A client with a tiny receive window, so a large response cannot be
/// buffered away between the server and it.
async fn slow_reader(addr: SocketAddr) -> TcpStream {
    let sock = TcpSocket::new_v4().unwrap();
    sock.set_recv_buffer_size(4096).unwrap();
    sock.connect(addr).await.unwrap()
}

/// Sends `GET path` and returns the status of the answer, leaving the body
/// unread on the socket.
async fn get_status(s: &mut TcpStream, path: &str, token: Option<&str>) -> u16 {
    status(s, "GET", path, token).await
}

async fn status(s: &mut TcpStream, method: &str, path: &str, token: Option<&str>) -> u16 {
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    let req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n") {
        s.read_exact(&mut b).await.unwrap();
        head.push(b[0]);
    }
    let line = String::from_utf8(head).unwrap();
    line.split(' ').nth(1).unwrap().parse().unwrap()
}

/// Polls `GET path` on fresh connections until one answers 200; how long
/// that took.
async fn until_served(addr: SocketAddr, path: &str, token: Option<&str>) -> Duration {
    let started = Instant::now();
    loop {
        let mut s = TcpStream::connect(addr).await.unwrap();
        if get_status(&mut s, path, token).await == 200 {
            return started.elapsed();
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "never served again"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A response that holds a permit in its body, as the read classes do,
/// and streams without end: the permit comes back only when the body is
/// dropped.
#[tokio::test]
async fn a_response_left_unread_releases_its_permit_after_the_body_idle_timeout() {
    let permits = Arc::new(Semaphore::new(1));
    let app = Router::new().route(
        "/hold",
        get(move || {
            let permits = permits.clone();
            async move {
                let Ok(permit) = permits.try_acquire_owned() else {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                };
                let chunk = Bytes::from(vec![b'x'; 64 * 1024]);
                let stream = futures_util::stream::repeat_with(move || {
                    let _held = &permit;
                    Ok::<_, std::io::Error>(chunk.clone())
                });
                axum::response::Response::new(Body::from_stream(stream))
            }
        }),
    );
    let idle = Duration::from_millis(500);
    let addr = start(app, opts(Duration::from_secs(30), idle)).await;

    let mut holder = slow_reader(addr).await;
    assert_eq!(get_status(&mut holder, "/hold", None).await, 200);
    let mut s = TcpStream::connect(addr).await.unwrap();
    assert_eq!(get_status(&mut s, "/hold", None).await, 503, "permit held");
    let took = until_served(addr, "/hold", None).await;
    assert!(took >= idle / 2, "served after {took:?}");
    drop(holder);
}

async fn call(app: &Router, method: Method, uri: &str, body: Vec<u8>) -> (StatusCode, Bytes) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    (status, resp.into_body().collect().await.unwrap().to_bytes())
}

/// The same through the real router: a token limited to one request at a
/// time streams a long log to a client that stops reading. Its concurrency
/// slot is held by the body until the body idle timeout drops it.
#[tokio::test]
async fn a_streamed_log_left_unread_frees_the_tokens_slot() {
    let tokens = serde_json::json!({ "tokens": [
        { "name": "a", "role": "write", "hash": hash_token(TOKEN), "concurrency": 1 },
    ]});
    let auth = Auth::parse(&tokens.to_string()).unwrap();
    let limiter = Limiter::build(Some(&auth), &Defaults::default())
        .unwrap()
        .map(Arc::new);
    let app = leep_server::router_with_limits(
        repo(),
        1 << 20,
        Some(auth),
        None,
        None,
        Duration::from_secs(60),
        limiter,
    );
    // More entries than one streamed chunk, with long messages, so the log
    // is megabytes of JSON.
    let message = "m".repeat(8 * 1024);
    let mut head: Option<ChangesetId> = None;
    for _ in 0..600 {
        let cs = Changeset {
            parents: head.into_iter().collect(),
            author: "t".into(),
            timestamp: 1,
            message: message.clone(),
            changes: BTreeMap::new(),
            extra: BTreeMap::new(),
        };
        let (status, body) = call(
            &app,
            Method::POST,
            "/v1/changesets",
            serde_json::to_vec(&cs).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        head = Some(
            serde_json::from_slice::<CreateChangesetResponse>(&body)
                .unwrap()
                .id,
        );
    }
    let head = head.unwrap();
    let cas = CasRefRequest {
        expected: None,
        new: Some(head),
        ..Default::default()
    };
    let (status, body) = call(
        &app,
        Method::POST,
        "/v1/refs/main",
        serde_json::to_vec(&cas).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");

    let idle = Duration::from_millis(700);
    let addr = start(app, opts(Duration::from_secs(30), idle)).await;
    let path = format!("/v1/log/{head}?limit=1000");
    let mut holder = slow_reader(addr).await;
    assert_eq!(get_status(&mut holder, &path, Some(TOKEN)).await, 200);
    let mut s = TcpStream::connect(addr).await.unwrap();
    assert_eq!(
        get_status(&mut s, "/v1/refs", Some(TOKEN)).await,
        429,
        "the unread log holds the token's slot"
    );
    let took = until_served(addr, "/v1/refs", Some(TOKEN)).await;
    assert!(took >= idle / 2, "served after {took:?}");
    drop(holder);
}

/// Callers wait in the kernel while the server accepts nobody: all of them
/// connect, not only the 128 tokio asks room for.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn hundreds_of_callers_connect_before_the_server_accepts_one() {
    const CALLERS: usize = 300;
    let limit = std::fs::read_to_string("/proc/sys/net/core/somaxconn").unwrap();
    if limit.trim().parse::<usize>().unwrap() < CALLERS {
        eprintln!("skipped: net.core.somaxconn is {}", limit.trim());
        return;
    }
    let listener = leep_server::conn::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = listener.local_addr().unwrap();
    let mut callers = Vec::new();
    for i in 0..CALLERS {
        let connect = TcpStream::connect(addr);
        match tokio::time::timeout(Duration::from_secs(5), connect).await {
            Ok(c) => callers.push(c.unwrap()),
            Err(_) => panic!("caller {i} got no answer"),
        }
    }
}

/// With every slot taken, a new connection is served once the connection
/// idle the longest gives way: not one with a request in progress, nor one
/// that finished its request later.
#[tokio::test]
async fn an_idle_connection_gives_its_slot_to_a_waiting_one() {
    let hold = Arc::new(Semaphore::new(0));
    let held = hold.clone();
    let app = Router::new().route("/", get(|| async { "" })).route(
        "/held",
        get(move || async move {
            let _ = held.acquire().await;
        }),
    );
    let long = Duration::from_secs(30);
    let addr = start(
        app,
        ServeOptions {
            max_connections: Some(3),
            ..opts(long, long)
        },
    )
    .await;
    let mut busy = TcpStream::connect(addr).await.unwrap();
    busy.write_all(b"GET /held HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    let mut old = TcpStream::connect(addr).await.unwrap();
    assert_eq!(get_status(&mut old, "/", None).await, 200);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut young = TcpStream::connect(addr).await.unwrap();
    assert_eq!(get_status(&mut young, "/", None).await, 200);

    let mut new = TcpStream::connect(addr).await.unwrap();
    let served = tokio::time::timeout(Duration::from_secs(10), get_status(&mut new, "/", None));
    assert_eq!(served.await.expect("no slot was given up"), 200);
    until_closed(old, Duration::from_secs(1)).await;

    hold.add_permits(1);
    let mut out = [0u8; 12];
    busy.read_exact(&mut out).await.unwrap();
    assert_eq!(&out, b"HTTP/1.1 200");
    // Nothing waits for a slot any more, so `young` keeps its own.
    let mut one = [0u8; 4096];
    while let Ok(Ok(n)) =
        tokio::time::timeout(Duration::from_millis(1_500), young.read(&mut one)).await
    {
        assert!(n > 0, "a connection nobody needed was closed");
    }
}

/// A caller told to come back in three seconds does so on the same connection,
/// though another waits for the slot; that one has it once nobody returns.
#[tokio::test]
async fn a_refused_caller_keeps_its_connection_until_it_was_to_return() {
    let busy = || async {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "3")],
        )
    };
    let app = Router::new()
        .route("/", get(|| async { "" }))
        .route("/busy", get(busy));
    let long = Duration::from_secs(30);
    let addr = start(
        app,
        ServeOptions {
            max_connections: Some(1),
            ..opts(long, long)
        },
    )
    .await;
    let mut refused = TcpStream::connect(addr).await.unwrap();
    assert_eq!(get_status(&mut refused, "/busy", None).await, 503);
    let mut new = TcpStream::connect(addr).await.unwrap();
    let served = tokio::spawn(async move { get_status(&mut new, "/", None).await });
    // Idle for longer than others may be.
    tokio::time::sleep(Duration::from_secs(6)).await;
    refused
        .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    let mut both = String::new();
    refused.read_to_string(&mut both).await.unwrap();
    assert!(both.contains("HTTP/1.1 200"), "{both}");
    assert_eq!(served.await.unwrap(), 200);
}

/// A request that is here before the slot is asked for is answered, though
/// the server has not read it yet.
#[tokio::test]
async fn a_connection_with_a_request_on_its_way_does_not_give_way() {
    const N: usize = 16;
    let app = Router::new().route("/", get(|| async { "" }));
    let long = Duration::from_secs(30);
    let addr = start(
        app,
        ServeOptions {
            max_connections: Some(N),
            ..opts(long, long)
        },
    )
    .await;
    let mut idle = Vec::new();
    let request = b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
    let mut head = Vec::new();
    for _ in 0..N {
        let mut c = TcpStream::connect(addr).await.unwrap();
        c.write_all(request).await.unwrap();
        head.clear();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(c.read_u8().await.unwrap());
        }
        idle.push(c);
    }
    tokio::time::sleep(Duration::from_millis(5_200)).await;
    // Blocking calls: the server, on this thread too, sees all of it at once.
    let waiting: Vec<_> = (0..N)
        .map(|_| std::net::TcpStream::connect(addr).unwrap())
        .collect();
    for c in &idle {
        assert_eq!(c.try_write(request).unwrap(), request.len());
    }
    // On a busy machine even the loopback takes a moment to deliver.
    std::thread::sleep(Duration::from_millis(100));
    for (i, c) in idle.iter_mut().enumerate() {
        let mut out = [0u8; 12];
        let read = tokio::time::timeout(Duration::from_secs(10), c.read_exact(&mut out));
        read.await
            .unwrap()
            .unwrap_or_else(|e| panic!("connection {i} was closed: {e}"));
        assert_eq!(&out, b"HTTP/1.1 200");
    }
    drop(waiting);
}

/// Opening connections and sending nothing takes no slot from a client that
/// sends requests: the silent one gives way first, once idle for five seconds.
#[tokio::test]
async fn a_connection_that_sent_no_request_gives_way_first() {
    let app = Router::new().route("/", get(|| async { "" }));
    let long = Duration::from_secs(30);
    let addr = start(
        app,
        ServeOptions {
            max_connections: Some(2),
            ..opts(long, long)
        },
    )
    .await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    assert_eq!(get_status(&mut client, "/", None).await, 200);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let silent = TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(5_300)).await;

    let mut new = TcpStream::connect(addr).await.unwrap();
    let served = tokio::time::timeout(Duration::from_secs(10), get_status(&mut new, "/", None));
    assert_eq!(served.await.expect("no slot was given up"), 200);
    until_closed(silent, Duration::from_secs(1)).await;
    let mut one = [0u8; 4096];
    while let Ok(Ok(n)) =
        tokio::time::timeout(Duration::from_millis(500), client.read(&mut one)).await
    {
        assert!(n > 0, "the working client lost its connection");
    }
}

/// A caller that only got answers anybody gets ranks, once idle, with those
/// that said nothing: the client with a token stays, though it was refused a
/// write.
#[tokio::test]
async fn a_connection_without_a_token_gives_way_before_one_at_work() {
    let tokens = serde_json::json!({ "tokens": [
        { "name": "a", "role": "read", "hash": hash_token(TOKEN) },
    ]});
    let long = Duration::from_secs(30);
    for path in ["/v1/health", "/v1/refs"] {
        let auth = Auth::parse(&tokens.to_string()).unwrap();
        let addr = start(
            leep_server::router_with_auth(repo(), 1 << 20, Some(auth)),
            ServeOptions {
                max_connections: Some(2),
                ..opts(long, long)
            },
        )
        .await;
        let mut client = TcpStream::connect(addr).await.unwrap();
        assert_eq!(
            status(&mut client, "POST", "/v1/land", Some(TOKEN)).await,
            403
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut stranger = TcpStream::connect(addr).await.unwrap();
        let got = get_status(&mut stranger, path, None).await;
        assert_eq!(got, if path == "/v1/health" { 200 } else { 401 });
        tokio::time::sleep(Duration::from_millis(5_300)).await;

        let mut new = TcpStream::connect(addr).await.unwrap();
        let served = get_status(&mut new, "/v1/refs", Some(TOKEN));
        let served = tokio::time::timeout(Duration::from_secs(10), served);
        assert_eq!(served.await.expect("no slot was given up"), 200);
        until_closed(stranger, Duration::from_secs(1)).await;
        let mut one = [0u8; 4096];
        while let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(500), client.read(&mut one)).await
        {
            assert!(n > 0, "the client with a token lost its connection");
        }
    }
}

/// An HTTP/2 peer that does not answer when its connection is to close holds
/// its slot for a while, but not the line: the next idle one is asked.
#[tokio::test]
async fn a_peer_that_will_not_close_does_not_hold_up_the_rest() {
    let app = Router::new().route("/", get(|| async { "" }));
    let long = Duration::from_secs(30);
    let addr = start(
        app,
        ServeOptions {
            max_connections: Some(2),
            ..opts(long, long)
        },
    )
    .await;
    let mut stubborn = TcpStream::connect(addr).await.unwrap();
    let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    // Empty SETTINGS, then `GET http:/` as stream 1, complete.
    hello.extend([0, 0, 0, 4, 0, 0, 0, 0, 0]);
    hello.extend([0, 0, 3, 1, 5, 0, 0, 0, 1, 0x82, 0x86, 0x84]);
    stubborn.write_all(&hello).await.unwrap();
    // The answer's HEADERS or DATA ends stream 1; nothing is said after it.
    loop {
        let mut head = [0u8; 9];
        stubborn.read_exact(&mut head).await.unwrap();
        let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
        stubborn.read_exact(&mut vec![0u8; len]).await.unwrap();
        if head[8] == 1 && head[4] & 1 == 1 {
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut idle = TcpStream::connect(addr).await.unwrap();
    assert_eq!(get_status(&mut idle, "/", None).await, 200);
    tokio::time::sleep(Duration::from_millis(1_500)).await;

    let mut new = TcpStream::connect(addr).await.unwrap();
    let served = tokio::time::timeout(Duration::from_secs(10), get_status(&mut new, "/", None));
    assert_eq!(served.await.expect("the line was held up"), 200);
    until_closed(idle, Duration::from_secs(1)).await;
}

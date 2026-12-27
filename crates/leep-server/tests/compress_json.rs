//! Compressed JSON answers on named routes (ADR 0149), through the real
//! router on memory stores. Every route the router has is asked with
//! `Accept-Encoding`, with the size floor lowered to one byte, so any 200
//! JSON answer of a route outside the list would come compressed: the test
//! fails when one does. The routes are read from the router's own source,
//! so a new route is covered without editing this test.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::{Extension, Router};
use bytes::Bytes;
use http_body_util::BodyExt;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath};
use leep_derive::Repo;
use leep_server::compress::{MinBytes, ROUTES};
use tower::ServiceExt;

/// A repository of 200 files on `main`, and its tip.
async fn app() -> (Router, ChangesetId, Hash) {
    let repo = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let mut changes = BTreeMap::new();
    let mut blobs = Vec::new();
    let mut first = None;
    for i in 0..200 {
        let body = format!("fn item_{i}() {{ println!(\"hello {i}\"); }}\n").repeat(20);
        let h = Hash::of_blob(body.as_bytes());
        first.get_or_insert(h);
        changes.insert(
            RepoPath::new(format!("src/m{:03}/f{i}.rs", i / 10)).unwrap(),
            FileChange::Modify {
                content: h,
                kind: FileKind::Regular,
                size: body.len() as u64,
            },
        );
        blobs.push((h, Bytes::from(body)));
    }
    repo.blobs().put_many(blobs).await.unwrap();
    let tip = repo
        .create_changeset(Changeset {
            parents: vec![],
            author: "agent".into(),
            timestamp: 1,
            message: "import".into(),
            changes,
            extra: BTreeMap::new(),
        })
        .await
        .unwrap();
    let app = leep_server::router(repo);
    let r = app
        .clone()
        .oneshot(
            Request::post("/v1/refs/main")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(r#"{{"expected":null,"new":"{tip}"}}"#)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    (app, tip, first.unwrap())
}

/// Every route pattern of the router, from its source.
fn routes() -> Vec<String> {
    let src = include_str!("../src/lib.rs");
    let mut out = Vec::new();
    let mut rest = src;
    while let Some(i) = rest.find(".route(") {
        rest = &rest[i + ".route(".len()..];
        let arg = rest.trim_start();
        if let Some(q) = arg.strip_prefix('"') {
            out.push(q[..q.find('"').unwrap()].to_string());
        } else if arg.starts_with("events::PATH") {
            out.push(leep_server::events::PATH.to_string());
        } else {
            panic!(
                "a route this test cannot read: {}",
                &arg[..40.min(arg.len())]
            );
        }
    }
    assert!(out.len() > 50, "{out:?}");
    out
}

/// A request path for `pattern`, with queries that make the named routes
/// answer 200.
fn concrete(pattern: &str, tip: ChangesetId, blob: Hash) -> String {
    let p = pattern
        .replace("{id}", &tip.to_string())
        .replace("{hash}", &blob.to_string())
        .replace("{prefix}", &tip.to_string()[..8])
        .replace("{*name}", "main")
        .replace("{*rev}", "main")
        .replace("{*path}", "src");
    let p = if p.contains('{') {
        // Any other parameter: a plain word.
        let mut s = String::new();
        let mut inside = false;
        for c in p.chars() {
            match c {
                '{' => inside = true,
                '}' => {
                    inside = false;
                    s.push('x');
                }
                _ if !inside => s.push(c),
                _ => {}
            }
        }
        s
    } else {
        p
    };
    match pattern {
        "/v1/diff" => format!("{p}?to={tip}"),
        "/v1/search/{*rev}" => format!("{p}?q=hello"),
        "/v1/blame/{id}" => format!("{p}?path=src/m000/f0.rs"),
        _ => p,
    }
}

struct Answer {
    status: StatusCode,
    encoding: Option<String>,
    vary: Vec<String>,
    body: Vec<u8>,
}

async fn ask(app: &Router, method: Method, uri: &str, accept: Option<&str>, min: usize) -> Answer {
    let mut b = Request::builder().method(method).uri(uri);
    // One Accept-Encoding line for each line of `accept`.
    for line in accept.into_iter().flat_map(|a| a.split('\n')) {
        b = b.header(header::ACCEPT_ENCODING, line);
    }
    let req = b.body(Body::empty()).unwrap();
    let app = app.clone().layer(Extension(MinBytes(min)));
    let r = tokio::time::timeout(Duration::from_secs(20), app.oneshot(req))
        .await
        .unwrap_or_else(|_| panic!("{uri} did not answer"))
        .unwrap();
    let status = r.status();
    let h = r.headers();
    let encoding = h
        .get(header::CONTENT_ENCODING)
        .map(|v| v.to_str().unwrap().to_string());
    let vary = h
        .get_all(header::VARY)
        .iter()
        .map(|v| v.to_str().unwrap().to_ascii_lowercase())
        .collect();
    let body = tokio::time::timeout(Duration::from_secs(20), r.into_body().collect())
        .await
        .unwrap_or_else(|_| panic!("{uri}: body did not end"))
        .unwrap()
        .to_bytes()
        .to_vec();
    Answer {
        status,
        encoding,
        vary,
        body,
    }
}

fn unpack(encoding: &str, body: &[u8]) -> Vec<u8> {
    match encoding {
        "zstd" => zstd::stream::decode_all(body).unwrap(),
        "gzip" => {
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(body)
                .read_to_end(&mut out)
                .unwrap();
            out
        }
        e => panic!("unknown coding {e}"),
    }
}

#[tokio::test]
async fn only_named_routes_compress() {
    let (app, tip, blob) = app().await;
    let mut named_ok = Vec::new();
    for pattern in routes() {
        let uri = concrete(&pattern, tip, blob);
        for method in [Method::GET, Method::POST] {
            let a = ask(&app, method.clone(), &uri, Some("gzip, zstd"), 1).await;
            let named = ROUTES.contains(&pattern.as_str()) && method == Method::GET;
            if !named {
                assert_eq!(
                    a.encoding, None,
                    "{method} {pattern} is not named in compress::ROUTES but came compressed"
                );
                continue;
            }
            assert!(
                a.vary.iter().any(|v| v.contains("accept-encoding")),
                "{pattern}: no Vary"
            );
            assert_eq!(
                a.status,
                StatusCode::OK,
                "{pattern}: {:?}",
                String::from_utf8_lossy(&a.body)
            );
            assert_eq!(a.encoding.as_deref(), Some("zstd"), "{pattern}");
            let raw = unpack("zstd", &a.body);
            serde_json::from_slice::<serde_json::Value>(&raw)
                .unwrap_or_else(|e| panic!("{pattern}: {e}"));
            named_ok.push(pattern.clone());
        }
    }
    named_ok.sort();
    let mut want: Vec<String> = ROUTES.iter().map(|s| s.to_string()).collect();
    want.sort();
    assert_eq!(named_ok, want, "every named route answered compressed");
}

#[tokio::test]
async fn coding_follows_accept_encoding_and_size() {
    let (app, tip, _) = app().await;
    let uri = format!("/v1/files/{tip}");
    let plain = ask(&app, Method::GET, &uri, None, 1).await;
    assert_eq!(plain.encoding, None, "no Accept-Encoding: as before");
    assert!(plain.vary.iter().any(|v| v.contains("accept-encoding")));
    // Every line counts: a later line refuses what an earlier one offered.
    let refused = ask(&app, Method::GET, &uri, Some("gzip\ngzip;q=0"), 1).await;
    assert_eq!(refused.encoding, None);
    let second = ask(&app, Method::GET, &uri, Some("identity\nzstd"), 1).await;
    assert_eq!(second.encoding.as_deref(), Some("zstd"));
    assert_eq!(unpack("zstd", &second.body), plain.body);
    let gz = ask(&app, Method::GET, &uri, Some("gzip"), 1).await;
    assert_eq!(gz.encoding.as_deref(), Some("gzip"));
    assert_eq!(unpack("gzip", &gz.body), plain.body);
    assert!(gz.body.len() < plain.body.len() / 3);
    let z = ask(&app, Method::GET, &uri, Some("zstd;q=0, gzip"), 1).await;
    assert_eq!(z.encoding.as_deref(), Some("gzip"));
    let z = ask(&app, Method::GET, &uri, Some("gzip;q=0.5, zstd"), 1).await;
    assert_eq!(z.encoding.as_deref(), Some("zstd"));
    assert_eq!(unpack("zstd", &z.body), plain.body);
    // The production floor: the refs list here is far below it.
    let small = ask(
        &app,
        Method::GET,
        "/v1/refs",
        Some("zstd"),
        leep_server::compress::MIN_BYTES,
    )
    .await;
    assert!(small.body.len() < leep_server::compress::MIN_BYTES);
    assert_eq!(small.encoding, None);
    // An error of a named route is never compressed.
    let missing = ask(
        &app,
        Method::GET,
        "/v1/blame/main?path=nope.rs",
        Some("zstd"),
        1,
    )
    .await;
    assert_ne!(missing.status, StatusCode::OK);
    assert_eq!(missing.encoding, None);
}

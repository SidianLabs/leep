//! Search row retention in the server (ADR 0102): two servers on one store,
//! with the passes set to run within seconds, retire the blob rows of
//! versions no head holds, keep every row of the head, and a search of an
//! old revision derives what it needs again. Runs on Postgres when
//! `LEEP_TEST_POSTGRES_URL` is set, on SQLite otherwise; run `cargo build
//! --workspace` first.

mod common;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use common::*;
use leep_core::api::{CreateChangesetResponse, LandRequest, LandResponse, SearchResponse};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath};

/// Passes every second, the first a second after start, a window of a
/// second and no allowance for clock skew.
const FLAGS: &[&str] = &[
    "--search-retention",
    "1s",
    "--search-retention-interval",
    "1s",
    "--debug-search-retention-first",
    "1s",
    "--debug-search-retention-skew",
    "0s",
];

fn land(addr: SocketAddr, parent: Option<ChangesetId>, path: &str, body: &str) -> ChangesetId {
    let h = Hash::of_blob(body.as_bytes());
    let (status, _) = http(addr, "PUT", &format!("/v1/blobs/{h}"), body.as_bytes()).unwrap();
    assert_eq!(status, 204);
    let mut changes = BTreeMap::new();
    changes.insert(
        RepoPath::new(path).unwrap(),
        FileChange::Modify {
            content: h,
            kind: FileKind::Regular,
            size: body.len() as u64,
        },
    );
    let cs = Changeset {
        parents: parent.into_iter().collect(),
        author: "Dev <dev@example.org>".into(),
        timestamp: 1_700_000_000,
        message: "edit".into(),
        changes,
        extra: BTreeMap::new(),
    };
    let (status, body) = http(
        addr,
        "POST",
        "/v1/changesets",
        &serde_json::to_vec(&cs).unwrap(),
    )
    .unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let made: CreateChangesetResponse = serde_json::from_slice(&body).unwrap();
    let req = LandRequest {
        changeset: made.id,
        target_ref: "main".into(),
        create: parent.is_none().then_some(true),
        land_id: None,
        expect: None,
    };
    let (status, body) =
        http(addr, "POST", "/v1/land", &serde_json::to_vec(&req).unwrap()).unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    match serde_json::from_slice(&body).unwrap() {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("{other:?}"),
    }
}

/// Create `name` at `id`, a ref log move that adds no new head.
fn land_ref(addr: SocketAddr, id: ChangesetId, name: &str) {
    let req = LandRequest {
        changeset: id,
        target_ref: name.into(),
        create: Some(true),
        land_id: None,
        expect: None,
    };
    let (status, body) =
        http(addr, "POST", "/v1/land", &serde_json::to_vec(&req).unwrap()).unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
}

fn search(addr: SocketAddr, rev: &str, q: &str) -> SearchResponse {
    let (status, _, body) = http_get(addr, &format!("/v1/search/{rev}?q={q}"), None);
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).unwrap()
}

/// The sum of a metric's samples whose labels contain every one of `labels`.
fn metric(addr: SocketAddr, name: &str, labels: &[&str]) -> f64 {
    let (status, _, body) = http_get(addr, "/metrics", None);
    assert_eq!(status, 200);
    body.lines()
        .filter(|l| l.starts_with(name) && labels.iter().all(|x| l.contains(x)))
        .filter_map(|l| l.rsplit_once(' ')?.1.parse::<f64>().ok())
        .sum()
}

/// The derived segment counters of the server whose metrics are at `m`,
/// one line each, for a timeout to say which step did not happen: passes
/// by outcome, filters expired by place, filter rounds ended early by
/// reason, rows retired, live segments and errors.
fn segment_counts(m: SocketAddr) -> String {
    let (status, _, body) = http_get(m, "/metrics", None);
    if status != 200 {
        return format!("  (metrics answered {status})");
    }
    let lines: Vec<String> = body
        .lines()
        .filter(|l| {
            [
                "leep_derived_segment_passes_total",
                "leep_derived_segment_filters_expired_total",
                "leep_derived_segment_filter_rounds_aborted_total",
                "leep_derived_segment_rows_retired_total",
                "leep_derived_segments_live",
                "leep_derived_segment_errors_total",
            ]
            .iter()
            .any(|n| l.starts_with(n))
        })
        .map(|l| format!("  {l}"))
        .collect();
    if lines.is_empty() {
        "  (none of them yet)".into()
    } else {
        lines.join("\n")
    }
}

fn wait_for(what: &str, secs: u64, mut done: impl FnMut() -> bool, log: impl Fn() -> String) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}\n{}", log());
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
fn servers_retire_rows_no_head_holds_and_keep_the_heads() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path();
    let pg = PgDb::create("leep_e2e");
    let stores = match &pg {
        Some(db) => Stores::with_meta(&work.join("data"), db.url.clone()),
        None => Stores::sqlite(&work.join("data")),
    };
    assert_ok(&server_cmd(&stores, &["migrate"]), "leep-server migrate");
    let mut servers = Vec::new();
    for _ in 0..2 {
        let mut flags = FLAGS.to_vec();
        flags.extend(["--metrics-listen", "127.0.0.1:0"]);
        let s = Server::start_with(0, &stores, work, &flags);
        let metrics = s.metrics_addr.unwrap();
        servers.push((s, metrics));
    }
    let addr = servers[0].0.addr;
    let mut body = String::new();
    let mut tip = None;
    let mut first = None;
    for i in 0..6 {
        body.push_str(&format!("fn version_{i}() {{ marker_{i}_alpha }}\n"));
        let id = land(addr, tip, "src/lib.rs", &body);
        first.get_or_insert(id);
        tip = Some(id);
        // Each head warmed, so each version has its row.
        wait_for(
            "the head warmed",
            30,
            || {
                search(addr, "main", "marker_0_alpha")
                    .stats
                    .blob_rows_derived
                    == 0
            },
            || servers[0].0.log_text(),
        );
        std::thread::sleep(Duration::from_millis(300));
    }
    let deleted = |m: SocketAddr| {
        metric(
            m,
            "leep_search_retention_rows_total",
            &["kind=\"blob-trigrams-v2\"", "outcome=\"deleted\""],
        )
    };
    wait_for(
        "a pass deleted the old versions' rows",
        60,
        || deleted(servers[0].1) + deleted(servers[1].1) >= 5.0,
        || servers[0].0.log_text() + &servers[1].0.log_text(),
    );
    // The head's row stayed; one old version's is derived again.
    let at_head = search(addr, "main", "marker_5_alpha");
    assert_eq!(at_head.matches.len(), 1);
    assert_eq!(at_head.stats.blob_rows_derived, 0);
    let old = search(addr, &first.unwrap().to_string(), "marker_0_alpha");
    assert_eq!(old.matches.len(), 1);
    assert_eq!(old.stats.blob_rows_derived, 1, "derived again on demand");
    // Both servers ran passes, one at a time under the lease, and neither
    // failed.
    for (s, m) in &servers {
        assert_eq!(
            metric(
                *m,
                "leep_search_retention_passes_total",
                &["outcome=\"error\""]
            ),
            0.0,
            "{}",
            s.log_text()
        );
        assert!(
            metric(*m, "leep_search_retention_passes_total", &[]) >= 1.0,
            "{}",
            s.log_text()
        );
    }
    drop(servers);
    let out = server_cmd(&stores, &["verify", "--full"]);
    assert_ok(&out, "leep-server verify --full");
    drop(pg);
}

/// Directory filters expire at rest (ADR 0109): an indexer under
/// `--indexing lease` and a query server under `--indexing off` (bounded
/// scans, which store nothing) share a store whose derived segment passes
/// retire rows and remove the filters of revisions no head in the window
/// holds, root first. After that, both still answer searches of an old
/// revision and of the head, and the store verifies.
#[test]
fn old_revisions_search_right_after_filters_expire() {
    let _g = serial();
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path();
    let pg = PgDb::create("leep_e2e");
    let stores = match &pg {
        Some(db) => Stores::with_meta(&work.join("data"), db.url.clone()),
        None => Stores::sqlite(&work.join("data")),
    };
    assert_ok(&server_cmd(&stores, &["migrate"]), "leep-server migrate");
    let segments: &[&str] = &[
        "--derived-segments",
        "retire",
        "--derived-segments-retire-families",
        "all",
        "--debug-derived-segments-small",
        "--debug-derived-segments-first",
        "0s",
        "--derived-segments-interval",
        "1s",
        "--derived-segments-expire-after",
        "1s",
        "--debug-derived-segments-expire-floor",
        "1",
    ];
    let mut servers = Vec::new();
    for indexing in ["lease", "off"] {
        let flags = |port: u16| {
            let mut flags: Vec<String> = FLAGS
                .iter()
                .chain(segments.iter())
                .map(|f| f.to_string())
                .collect();
            flags.extend(
                ["--metrics-listen", "127.0.0.1:0", "--indexing", indexing].map(String::from),
            );
            if indexing == "lease" {
                flags.extend(["--advertise-url".into(), format!("http://127.0.0.1:{port}")]);
            }
            flags
        };
        let s = Server::start_advertised(&stores, work, flags);
        let metrics = s.metrics_addr.unwrap();
        servers.push((s, metrics));
    }
    let (indexer, query) = (servers[0].0.addr, servers[1].0.addr);
    let log = || servers[0].0.log_text() + &servers[1].0.log_text();
    let mut bodies = [String::new(), String::new()];
    let mut tip = None;
    let mut ids = Vec::new();
    for i in 0..6 {
        let (path, body) = if i % 2 == 0 {
            ("src/a/lib.rs", &mut bodies[0])
        } else {
            ("src/b/lib.rs", &mut bodies[1])
        };
        body.push_str(&format!("fn version_{i}() {{ marker_{i}_alpha }}\n"));
        let id = land(indexer, tip, path, body);
        ids.push(id);
        tip = Some(id);
        wait_for(
            "the head warmed",
            30,
            || {
                search(indexer, "main", &format!("marker_{i}_alpha"))
                    .stats
                    .blob_rows_derived
                    == 0
            },
            log,
        );
        std::thread::sleep(Duration::from_millis(300));
    }
    // A pass walks what retention keeps live again only when the ref log
    // moves (or an hour on), and keeps the heads of every move inside the
    // window as of that walk. The first walk after the last land may come
    // while the early lands are still inside it, and with lands close
    // together leave fewer than two filters dead until the ref log moves.
    // So move it once every land has left the window (1 s, stamps of
    // whole seconds, no allowance for skew), with a ref of its own at the
    // head: the walk then keeps only the head.
    std::thread::sleep(Duration::from_secs(3));
    land_ref(indexer, tip.unwrap(), "after-the-window");
    let expired = |m: SocketAddr| metric(m, "leep_derived_segment_filters_expired_total", &[]);
    wait_for(
        "a derived segment pass removed dead directory filters",
        90,
        || expired(servers[0].1) + expired(servers[1].1) >= 2.0,
        || {
            format!(
                "indexer:\n{}\nquery server:\n{}\n{}",
                segment_counts(servers[0].1),
                segment_counts(servers[1].1),
                log()
            )
        },
    );
    for addr in [indexer, query] {
        for (rev, q) in [
            (ids[0].to_string(), "marker_0_alpha"),
            (ids[3].to_string(), "marker_1_alpha"),
            ("main".to_string(), "marker_4_alpha"),
            ("main".to_string(), "marker_5_alpha"),
        ] {
            let found = search(addr, &rev, q);
            assert_eq!(found.matches.len(), 1, "{rev} {q}: {found:?}\n{}", log());
        }
        let none = search(addr, &ids[0].to_string(), "marker_1_alpha");
        assert!(none.matches.is_empty(), "{none:?}");
    }
    for (s, m) in &servers {
        assert_eq!(
            metric(
                *m,
                "leep_derived_segment_passes_total",
                &["outcome=\"error\""]
            ),
            0.0,
            "{}",
            s.log_text()
        );
    }
    drop(servers);
    let out = server_cmd(&stores, &["verify", "--full"]);
    assert_ok(&out, "leep-server verify --full");
    drop(pg);
}

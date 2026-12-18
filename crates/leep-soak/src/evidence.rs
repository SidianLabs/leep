//! Evidence for a violation that names a missing tree: enough, saved in the
//! out directory, to tell from the run alone whether a read went outside the
//! scope that derives the tree (the data is all there; a fresh server reads
//! it) or gc deleted something live (nothing reads it any more).
//!
//! Each capture asks the run's own server again, then servers started fresh
//! on the same stores (empty caches), so nothing it reads is what the failed
//! request had in memory. It writes `evidence-tree-<hash12>.json` after each
//! step, so a capture cut short still leaves what it found.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use serde_json::{json, Value};

use crate::ops::{Server, Stores};
use crate::shared::Shared;
use std::sync::atomic::Ordering;

/// Captures per run: each starts servers, and the first few say it all.
const MAX_CAPTURES: usize = 3;
/// First parents walked from the failing changeset towards a stored root.
const MAX_WALK: usize = 16;
/// gc's rows about a blob, keyed by its hash.
const GC_KINDS: &[&str] = &[
    "blob-condemned-v1",
    "blob-rescue-v1",
    "blob-doom-v1",
    "blob-doom-seen-v1",
    "blob-claim-v1",
];

pub struct Ctx {
    pub server: Arc<Server>,
    pub stores: Stores,
    pub out: PathBuf,
    pub base: String,
    pub token: Option<String>,
}

/// The tree a server answer names as missing: `tree <64 hex>`.
pub fn tree_named(body: &str) -> Option<String> {
    let mut rest = body;
    while let Some(i) = rest.find("tree ") {
        let after = &rest[i + 5..];
        let h: String = after.chars().take(64).collect();
        if h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
            let next = after[64..].chars().next();
            if !next.is_some_and(|c| c.is_ascii_hexdigit()) {
                return Some(h.to_ascii_lowercase());
            }
        }
        rest = after;
    }
    None
}

/// The first 64-hex segment of a request path: the changeset it read.
fn changeset_in(path: &str) -> Option<String> {
    path.split(['/', '?', '&', '='])
        .find(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_string)
}

/// The file or directory a request named, from `path=` or `prefix=`.
fn file_in(path: &str) -> Option<String> {
    let q = path.split_once('?')?.1;
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == "path" || k == "prefix").then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Start a capture for a violation that names a missing tree, unless this
/// tree was captured already or the run has had its share. A 500 hides what
/// went wrong from the client, so for one the tree is the newest missing
/// tree in `server.log` (its lines carry no request id; the capture says the
/// tree came from there). Not during the final steps: the stores are then no
/// longer as the run left them.
pub fn on_violation(sh: &Shared, kind: &str, detail: &str) {
    if sh.finishing.load(Ordering::Relaxed) {
        return;
    }
    let Some(ctx) = sh.evidence.get().cloned() else {
        return;
    };
    let (tree, log_line) = match tree_named(detail) {
        Some(t) => (t, None),
        None if kind == "server_error" && detail.contains(" 500 ") => {
            match newest_missing_tree(&ctx.out.join("server.log")) {
                Some((t, line)) => (t, Some(line)),
                None => return,
            }
        }
        None => return,
    };
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    {
        let mut seen = sh.evidence_seen.lock().unwrap();
        if seen.len() >= MAX_CAPTURES || !seen.insert(tree.clone()) {
            return;
        }
    }
    let path = detail
        .split_whitespace()
        .find(|w| w.starts_with("/v1/"))
        .map(str::to_string);
    // Only a read is asked again; the method is not in the violation.
    let repeat = path.as_deref().filter(|p| is_read(p)).map(str::to_string);
    let first = json!({
        "kind": kind,
        "detail": detail.chars().take(2000).collect::<String>(),
        "path": path,
        "repeat": repeat,
        "tree_from_server_log": log_line,
        "at_secs": sh.now_secs(),
    });
    let task = rt.spawn(async move {
        capture(ctx, tree, first).await;
    });
    sh.evidence_tasks.lock().unwrap().push(task);
}

/// A path the harness only ever GETs.
fn is_read(path: &str) -> bool {
    const READS: &[&str] = &[
        "/v1/blame",
        "/v1/blobs/",
        "/v1/diff",
        "/v1/file",
        "/v1/last-change",
        "/v1/log",
        "/v1/provenance",
        "/v1/reflog",
        "/v1/search",
        "/v1/tree/",
    ];
    if READS.iter().any(|r| path.starts_with(r)) {
        return true;
    }
    // GET /v1/changesets/{id}, not its signatures or reviews.
    path.strip_prefix("/v1/changesets/")
        .map(|rest| rest.split('?').next().unwrap_or_default())
        .is_some_and(|id| id.len() == 64 && !id.contains('/'))
}

/// The newest "missing" line naming a tree in the last 256 KiB of `log`.
fn newest_missing_tree(log: &Path) -> Option<(String, String)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(log).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(256 * 1024)))
        .ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    text.lines().rev().find_map(|l| {
        if !l.contains("missing") {
            return None;
        }
        tree_named(l).map(|t| (t, l.chars().take(1000).collect()))
    })
}

struct Doc {
    file: PathBuf,
    v: Value,
}

impl Doc {
    fn set(&mut self, k: &str, v: Value) {
        self.v[k] = v;
        let _ = std::fs::write(
            &self.file,
            serde_json::to_string_pretty(&self.v).unwrap_or_default(),
        );
    }
}

struct Http {
    client: Client,
    token: Option<String>,
}

impl Http {
    /// Status, the `leep-version` header and up to 4 KiB of the body.
    async fn get(&self, base: &str, path: &str) -> Value {
        let mut rq = self.client.get(format!("{base}{path}"));
        if let Some(t) = &self.token {
            rq = rq.bearer_auth(t);
        }
        match rq.send().await {
            Ok(r) => {
                let status = r.status().as_u16();
                let version = r
                    .headers()
                    .get(leep_core::version::VERSION_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let body = r.bytes().await.map(|b| b.to_vec()).unwrap_or_default();
                json!({
                    "status": status,
                    "version": version,
                    "bytes": body.len(),
                    "body": String::from_utf8_lossy(&body[..body.len().min(4096)]),
                })
            }
            Err(e) => json!({ "error": e.to_string() }),
        }
    }
}

fn status(v: &Value) -> u16 {
    v["status"].as_u64().unwrap_or(0) as u16
}

fn body_has(v: &Value, h: &str) -> bool {
    v["body"].as_str().is_some_and(|b| b.contains(h))
}

/// A server on the run's stores with empty caches, for one question.
async fn fresh(ctx: &Ctx, tag: &str, n: usize) -> Result<Server, String> {
    let s = ctx
        .server
        .fresh(ctx.out.join(format!("evidence-tree-{tag}-server-{n}.log")));
    match tokio::time::timeout(Duration::from_secs(120), s.start()).await {
        Ok(Ok(())) => Ok(s),
        Ok(Err(e)) => Err(format!("{e:#}")),
        Err(_) => Err("not healthy within 120s".into()),
    }
}

async fn capture(ctx: Arc<Ctx>, tree: String, first: Value) {
    let tag = tree[..12].to_string();
    let path = first["repeat"].as_str().map(str::to_string);
    let mut doc = Doc {
        file: ctx.out.join(format!("evidence-tree-{tag}.json")),
        v: json!({ "tree": tree }),
    };
    eprintln!(
        "evidence: tree {tag} named by a {} violation; saving to {}",
        first["kind"].as_str().unwrap_or("?"),
        doc.file.display()
    );
    let http = Http {
        client: Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(120))
            .build()
            .expect("http client"),
        token: ctx.token.clone(),
    };
    let named = first["path"].as_str();
    let cs = named.and_then(changeset_in);
    let file = named.and_then(file_in);
    let health = http.get(&ctx.base, "/v1/health").await;

    // a. What failed.
    doc.set(
        "request",
        json!({
            "failed": first,
            "changeset": cs,
            "file": file,
            "server_version": health["version"],
        }),
    );

    // e1. The same request again, at once, on the same server.
    let none = || json!({ "note": "not repeated: the violation names no read" });
    let again = match &path {
        Some(p) => http.get(&ctx.base, p).await,
        None => none(),
    };
    doc.set("same_server_again", again);

    // e2. The same request on a server with empty caches.
    let mut n = 1;
    let fresh_answer = match fresh(&ctx, &tag, n).await {
        Ok(s) => {
            let a = match &path {
                Some(p) => http.get(&s.url(), p).await,
                None => none(),
            };
            // b. The tree's bytes, read from the blob store only.
            let blob = http.get(&s.url(), &format!("/v1/blobs/{tree}")).await;
            s.stop(true).await;
            doc.set(
                "blob",
                json!({ "status": status(&blob), "bytes": blob["bytes"] }),
            );
            a
        }
        Err(e) => json!({ "error": format!("starting a fresh server: {e}") }),
    };
    doc.set("fresh_server", fresh_answer.clone());

    // b. What gc recorded about it.
    let gc_rows = if ctx.stores.meta.starts_with("postgres") {
        match crate::pg::rows_keyed(&ctx.stores.meta, &tree).await {
            Ok(rows) => json!(rows
                .into_iter()
                .filter(|(k, _)| GC_KINDS.contains(&k.as_str()) || k.starts_with("cs-"))
                .map(|(k, v)| json!({ "kind": k, "value": v }))
                .collect::<Vec<_>>()),
            Err(e) => json!({ "error": format!("{e:#}") }),
        }
    } else {
        json!({ "note": "not read: the meta store is not Postgres" })
    };
    let gc_log = gc_log_lines(&ctx.out.join("gc.log"), &tree);
    doc.set("gc", json!({ "rows": gc_rows, "log": gc_log }));

    // c. Who holds the tree: first parents from the failing changeset down
    //    to one whose root tree is stored, each asked on a fresh server.
    let mut walk = Vec::new();
    let mut next = cs.clone();
    let dirs = dir_prefixes(file.as_deref());
    while let Some(c) = next.take() {
        if walk.len() >= MAX_WALK {
            break;
        }
        let info = http.get(&ctx.base, &format!("/v1/changesets/{c}")).await;
        let parsed: Option<Value> = info["body"]
            .as_str()
            .and_then(|b| serde_json::from_str(b).ok());
        let root = parsed
            .as_ref()
            .and_then(|p| p["root_tree"].as_str())
            .map(str::to_string);
        let parents: Vec<String> = parsed
            .as_ref()
            .and_then(|p| p["changeset"]["parents"].as_array())
            .map(|ps| {
                ps.iter()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let mut step = json!({
            "changeset": c,
            "status": status(&info),
            "root_tree": root,
            "parents": parents,
        });
        let mut root_stored = false;
        if let Some(r) = &root {
            let b = http.get(&ctx.base, &format!("/v1/blobs/{r}")).await;
            root_stored = status(&b) == 200;
            step["root_stored"] = json!(root_stored);
        }
        n += 1;
        match fresh(&ctx, &tag, n).await {
            Ok(s) => {
                let mut held = Vec::new();
                for d in &dirs {
                    let a = http.get(&s.url(), &format!("/v1/tree/{c}?path={d}")).await;
                    held.push(json!({
                        "dir": d,
                        "status": status(&a),
                        "names_tree": body_has(&a, &tree),
                    }));
                }
                s.stop(true).await;
                step["holder_check"] = json!(held);
            }
            Err(e) => step["holder_check"] = json!({ "error": e }),
        }
        walk.push(step);
        doc.set("walk", json!(walk));
        if root_stored || status(&info) != 200 {
            break;
        }
        next = parents.into_iter().next();
    }

    // d. What it was.
    let held = walk.iter().any(|s| {
        s["holder_check"]
            .as_array()
            .is_some_and(|hs| hs.iter().any(|h| h["names_tree"] == json!(true)))
    });
    // A gc.log line that only says gc could not read the tree is not gc
    // having condemned it.
    let gc_recorded = gc_rows.as_array().is_some_and(|r| !r.is_empty())
        || gc_log
            .iter()
            .any(|l| !l.contains("not found") && !l.contains("missing"));
    let blob_missing = status(&doc.v["blob"]) == 404;
    let fresh_fails = status(&fresh_answer) >= 400;
    let verdict = if status(&fresh_answer) == 200 {
        "read outside its scope, no data lost: a server with empty caches answers the same request"
    } else if blob_missing && gc_recorded && (held || fresh_fails) {
        "gc deleted live data: the tree is still needed, its bytes are gone and gc recorded them"
    } else if blob_missing && !gc_recorded {
        "data missing, not by gc as far as the run shows: the tree's bytes are gone and gc recorded nothing about them"
    } else {
        "unclassified: see the sections above"
    };
    doc.set("verdict", json!(verdict));
    eprintln!("evidence: tree {tag}: {verdict}");
}

/// "", "a", "a/b" for the file "a/b/c": the directories whose listings name
/// the trees on its way.
fn dir_prefixes(file: Option<&str>) -> Vec<String> {
    let mut out = vec![String::new()];
    let Some(f) = file else {
        return out;
    };
    let parts: Vec<&str> = f.trim_matches('/').split('/').collect();
    for i in 1..parts.len() {
        out.push(parts[..i].join("/"));
    }
    // A directory request names the directory itself.
    if !f.is_empty() {
        let whole = f.trim_matches('/').to_string();
        if !out.contains(&whole) {
            out.push(whole);
        }
    }
    out
}

fn gc_log_lines(log: &Path, tree: &str) -> Vec<String> {
    let short = &tree[..12];
    std::fs::read_to_string(log)
        .map(|t| {
            t.lines()
                .filter(|l| l.contains(tree) || l.contains(short))
                .take(50)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tree_and_the_request_are_read_back() {
        let h = "ab".repeat(32);
        let c = "cd".repeat(32);
        assert_eq!(
            tree_named(&format!(r#"{{"error":"tree {h} not found"}}"#)),
            Some(h.clone())
        );
        assert_eq!(tree_named("tree abcdef"), None);
        assert_eq!(tree_named(&format!("tree {h}00")), None);
        let p = format!("/v1/files/{c}?path=src%2Fa%20b.rs");
        assert_eq!(changeset_in(&p), Some(c.clone()));
        assert_eq!(file_in(&p).as_deref(), Some("src/a b.rs"));
        assert_eq!(
            dir_prefixes(Some("src/x/a.rs")),
            vec!["", "src", "src/x", "src/x/a.rs"]
        );
        assert_eq!(dir_prefixes(None), vec![""]);
        assert!(is_read(&p));
        assert!(is_read(&format!("/v1/changesets/{c}")));
        assert!(!is_read(&format!("/v1/changesets/{c}/signatures")));
        assert!(!is_read("/v1/land"));
        assert!(!is_read("/v1/refs/main"));
    }
}

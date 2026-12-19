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

fn is_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `s` percent-encoded for a query value; `/` is left as it is.
fn query_value(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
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
            // Bytes, not a str slice: the two after `%` may be part of a
            // multibyte character.
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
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
    if sh.finishing.load(Ordering::Relaxed) || sh.evidence_closed.load(Ordering::Relaxed) {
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
    // Checked again under the lock the final steps close it with, so no
    // capture starts that they do not wait for.
    let mut tasks = sh.evidence_tasks.lock().unwrap();
    if sh.evidence_closed.load(Ordering::Relaxed) {
        return;
    }
    tasks.push(rt.spawn(async move {
        capture(ctx, tree, first).await;
    }));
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
    if let Some(e) = fresh_answer["error"].as_str() {
        doc.set("blob", json!({ "error": e }));
    }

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
        // Ids from the server go into URLs only as 64 hex digits.
        let root = parsed
            .as_ref()
            .and_then(|p| p["root_tree"].as_str())
            .filter(|h| is_hash(h))
            .map(str::to_string);
        let parents: Vec<String> = parsed
            .as_ref()
            .and_then(|p| p["changeset"]["parents"].as_array())
            .map(|ps| {
                ps.iter()
                    .filter_map(|p| p.as_str().filter(|h| is_hash(h)).map(str::to_string))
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
                    let a = http
                        .get(&s.url(), &format!("/v1/tree/{c}?path={}", query_value(d)))
                        .await;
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

    // d. What it was. An answer that never came (no fresh server, a
    // transport failure or a timeout) is unknown, not a failed read.
    let (condemned, gc_named) = gc_facts(&gc_rows, &gc_log);
    let stored = match answer(&doc.v["blob"]) {
        Some(200) => Some(true),
        Some(404) => Some(false),
        _ => None,
    };
    let fresh_read = path.as_ref().and(match answer(&fresh_answer) {
        Some(200) => Some(true),
        Some(s) if s >= 400 => Some(false),
        _ => None,
    });
    let mut unknown = Vec::new();
    if let Some(e) = fresh_answer["error"].as_str() {
        unknown.push(e.to_string());
    } else {
        if path.is_some() && fresh_read.is_none() {
            unknown.push("the read on the fresh server got no answer".to_string());
        }
        if stored.is_none() {
            unknown.push("the blob read on the fresh server got no answer".to_string());
        }
    }
    let facts = Facts {
        stored,
        fresh_read,
        stored_root_found: walk
            .iter()
            .any(|s| s["status"] == json!(200) && s["root_stored"] == json!(true)),
        held: walk.iter().any(|s| {
            s["holder_check"]
                .as_array()
                .is_some_and(|hs| hs.iter().any(|h| h["names_tree"] == json!(true)))
        }),
        condemned,
        gc_named,
        unknown,
    };
    doc.set("facts", serde_json::to_value(&facts).unwrap_or_default());
    let verdict = verdict(&facts);
    doc.set("verdict", json!(verdict));
    eprintln!("evidence: tree {tag}: {verdict}");
}

/// gc's records that it meant to delete a blob.
const CONDEMNING_KINDS: &[&str] = &["blob-condemned-v1", "blob-doom-v1"];

/// What the capture found, as the verdict reads it.
#[derive(Debug, Default, serde::Serialize)]
struct Facts {
    /// The blob store has the tree's bytes (a fresh server's `/v1/blobs`
    /// answered 200, or 404 for no); `None` when it gave no answer. A lazily
    /// created tree is never stored, so its absence alone is no loss.
    stored: Option<bool>,
    /// The failed read, asked again of a fresh server: answered 200, or 4xx
    /// or 5xx; `None` when the violation named no read to repeat or no
    /// answer came.
    fresh_read: Option<bool>,
    /// The walk down first parents reached a changeset whose root tree is
    /// stored: one below which an unstored tree derives.
    stored_root_found: bool,
    /// A fresh server's listing under a walked changeset names the tree.
    held: bool,
    /// gc condemned or doomed the blob: a `blob-condemned-v1` or
    /// `blob-doom-v1` row. Rows only: gc prints counts ("condemned: N
    /// blobs, B bytes", "collect: rescued by reference: N"), never a
    /// hash, so no `gc.log` line can say it.
    condemned: bool,
    /// gc has any row about the hash, or a `gc.log` line names it other
    /// than to say it could not be read (one with "not found" or
    /// "missing").
    gc_named: bool,
    /// What could not be asked, and why; any of it leaves the verdict
    /// unclassified unless the facts known decide it.
    unknown: Vec<String>,
}

/// `condemned` and `gc_named` from gc's rows about the hash and the
/// `gc.log` lines naming it.
fn gc_facts(rows: &Value, log: &[String]) -> (bool, bool) {
    let rows = rows.as_array().map(Vec::as_slice).unwrap_or_default();
    let condemned = rows
        .iter()
        .any(|r| CONDEMNING_KINDS.contains(&r["kind"].as_str().unwrap_or_default()));
    let named = !rows.is_empty()
        || log
            .iter()
            .any(|l| !l.contains("not found") && !l.contains("missing"));
    (condemned, named)
}

/// The status of an answer, `None` when there was none.
fn answer(v: &Value) -> Option<u16> {
    v["status"].as_u64().map(|s| s as u16)
}

/// The verdict, and exactly what each needs:
/// - read outside its scope, no data lost: a fresh server reads it
///   (`fresh_read` is `Some(true)`), and the tree is stored or the walk
///   found a stored root it derives below;
/// - gc deleted live data: known not stored (`stored` is `Some(false)`),
///   gc condemned it, and it is still needed (`held`, or a fresh server
///   fails the read too);
/// - data missing, not by gc as far as the run shows: known not stored, a
///   fresh server fails the read, and gc never named the hash;
/// - otherwise unclassified, as when a fresh server could not be asked.
fn verdict(f: &Facts) -> &'static str {
    if f.fresh_read == Some(true) && (f.stored == Some(true) || f.stored_root_found) {
        "read outside its scope, no data lost: a server with empty caches reads it, and it is stored or derives below a stored root"
    } else if f.stored == Some(false) && f.condemned && (f.held || f.fresh_read == Some(false)) {
        "gc deleted live data: the tree is still needed, its bytes are gone, and gc condemned them"
    } else if f.stored == Some(false) && f.fresh_read == Some(false) && !f.gc_named {
        "data missing, not by gc as far as the run shows: a server with empty caches fails too, and gc never named the tree"
    } else {
        "unclassified: see the facts and the sections above"
    }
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
        assert_eq!(query_value("a b/c&d"), "a%20b/c%26d");
        assert!(is_hash(&h) && !is_hash("ab"));
        assert!(is_read(&p));
        assert!(is_read(&format!("/v1/changesets/{c}")));
        assert!(!is_read(&format!("/v1/changesets/{c}/signatures")));
        assert!(!is_read("/v1/land"));
        assert!(!is_read("/v1/refs/main"));
    }

    #[test]
    fn each_verdict_needs_all_it_names() {
        let v = |f: Facts| verdict(&f).split(':').next().unwrap().to_string();
        let scope = "read outside its scope, no data lost";
        let gc = "gc deleted live data";
        let missing = "data missing, not by gc as far as the run shows";
        let unclassified = "unclassified";
        let read = |ok| Facts {
            fresh_read: Some(ok),
            ..Default::default()
        };
        // Read on a fresh server, but neither stored nor below a stored
        // root: not shown to be whole.
        assert_eq!(v(read(true)), unclassified);
        assert_eq!(
            v(Facts {
                stored_root_found: true,
                ..read(true)
            }),
            scope
        );
        assert_eq!(
            v(Facts {
                stored: Some(true),
                ..read(true)
            }),
            scope
        );
        // A rescue row alone is not a condemnation.
        let rescue = json!([{ "kind": "blob-rescue-v1", "value": "01" }]);
        let (condemned, gc_named) = gc_facts(&rescue, &[]);
        assert!(!condemned && gc_named);
        let f = Facts {
            stored: Some(false),
            condemned,
            gc_named,
            ..read(false)
        };
        assert_eq!(v(f), unclassified);
        let doom = json!([{ "kind": "blob-doom-v1", "value": "01" }]);
        let (condemned, gc_named) = gc_facts(&doom, &[]);
        assert!(condemned && gc_named);
        let f = Facts {
            stored: Some(false),
            condemned,
            gc_named,
            ..read(false)
        };
        assert_eq!(v(f), gc);
        let f = Facts {
            stored: Some(false),
            held: true,
            condemned,
            gc_named,
            ..Default::default()
        };
        assert_eq!(v(f), gc);
        // gc saying it could not read the tree is not gc naming it.
        let (_, named) = gc_facts(&json!([]), &["Error: not found: tree ab".to_string()]);
        assert!(!named);
        assert_eq!(
            v(Facts {
                stored: Some(false),
                ..read(false)
            }),
            missing
        );
        // No fresh server, or no answer: nothing is known about the bytes or
        // the read, so nothing is concluded, whatever gc recorded.
        let unasked = Facts {
            condemned: true,
            gc_named: true,
            held: true,
            unknown: vec!["starting a fresh server: not healthy".into()],
            ..Default::default()
        };
        assert_eq!(v(unasked), unclassified);
        assert_eq!(
            v(Facts {
                stored: None,
                ..read(false)
            }),
            unclassified
        );
        assert_eq!(v(Facts::default()), unclassified);
    }
}

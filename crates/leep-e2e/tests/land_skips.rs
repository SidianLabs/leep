//! What `leep land` and `leep cherry-pick` say about a change the target
//! already has in its history: never only that it is there, as the target
//! may have reverted it since. Then they name the revert, and reverting it
//! brings the change back (ADR 0135).

mod common;

use std::path::{Path, PathBuf};

use common::*;

struct Setup {
    _tmp: tempfile::TempDir,
    client: Client,
    /// The working copy that lands the pick.
    a: PathBuf,
    /// Another one, that moves `main` meanwhile.
    b: PathBuf,
    /// `main` two changesets before `A`.
    base: String,
    /// `A`, on `main`.
    a_id: String,
    /// The revert of `A` on `main`.
    r: String,
    server: Server,
}

fn head(c: &Client, wc: &Path) -> String {
    c.json(wc, &["log", "-n", "1", "main"])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// `A` lands on `main` and is reverted there.
fn setup() -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let server = Server::start(&stores, tmp.path());
    let client = Client::new(&server.url, &tmp.path().join("cache"));
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    for wc in [&a, &b] {
        std::fs::create_dir(wc).unwrap();
        client.ok(wc, &["init"]);
    }
    write(&a, "f.txt", "1\n2\n3\n");
    client.ok(&a, &["commit", "-m", "base"]);
    client.ok(&a, &["land", "--ref", "main"]);
    let base = head(&client, &a);
    // So a pick onto `base` is a copy, not `A` itself.
    write(&a, "y.txt", "y\n");
    client.ok(&a, &["commit", "-m", "y"]);
    client.ok(&a, &["land", "--ref", "main"]);
    write(&a, "f.txt", "A\n2\n3\n");
    client.ok(&a, &["commit", "-m", "A"]);
    client.ok(&a, &["land", "--ref", "main"]);
    let a_id = head(&client, &a);
    client.ok(&a, &["revert", &a_id]);
    client.ok(&a, &["land", "--ref", "main"]);
    let r = head(&client, &a);
    client.ok(&b, &["sync"]);
    Setup {
        _tmp: tmp,
        client,
        a,
        b,
        base,
        a_id,
        r,
        server,
    }
}

/// A pick of `A` made on `main` from before `A`, with `x` below it when
/// `below`: the land leaves the pick out, as `main`'s history has `A`.
fn pick_on_old_base(s: &Setup, below: bool) -> String {
    s.client.ok(&s.a, &["checkout", &s.base]);
    if below {
        write(&s.a, "x.txt", "x\n");
        s.client.ok(&s.a, &["commit", "-m", "x"]);
    }
    s.client.ok(&s.a, &["cherry-pick", &s.a_id]);
    s.client.json(&s.a, &["log", "-n", "1"])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn main_f(s: &Setup) -> String {
    s.client.ok(&s.a, &["cat", "main", "f.txt"])
}

/// Every commit is left out: the land says nothing new landed, names the
/// revert and the command, and `leep revert` of the revert, landed as a
/// fast-forward, brings the change back.
#[test]
fn a_land_of_only_a_reverted_change_names_the_revert_and_lands_nothing() {
    let s = setup();
    let p = pick_on_old_base(&s, false);
    let before = head(&s.client, &s.a);
    let v = s.client.json(&s.a, &["land", "--ref", "main"]);
    // The server's fields as it sent them, and the revert apart.
    assert_eq!(v["moved"], false, "{v}");
    assert_eq!(v["skipped"][0]["changeset"], p.as_str(), "{v}");
    assert_eq!(v["skipped"][0]["reason"], "original_in_history", "{v}");
    assert_eq!(v["skipped"][0]["evidence"], s.a_id.as_str(), "{v}");
    assert_eq!(v["skipped"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["skipped_reverted_by"][0]["changeset"], p.as_str(), "{v}");
    assert_eq!(
        v["skipped_reverted_by"][0]["reverted_by"],
        s.r.as_str(),
        "{v}"
    );
    assert_eq!(head(&s.client, &s.a), before, "main moved");
    // The words, from the same land again.
    s.client.ok(&s.a, &["reset", "--hard", &p]);
    let text = s.client.ok(&s.a, &["land", "--ref", "main"]);
    let line = format!(
        "Skipped {}: main's history already has its original {}, which {} reverted since; \
         `leep revert {}` brings its change back",
        &p[..12],
        &s.a_id[..12],
        &s.r[..12],
        s.r
    );
    assert!(text.contains(&line), "{text}");
    assert!(text.contains("Nothing new landed: main"), "{text}");
    assert!(!text.contains("was already on main"), "{text}");
    assert!(!text.contains("Landed "), "{text}");
    assert_eq!(main_f(&s), "1\n2\n3\n");
    // The way back, as a fast-forward.
    s.client.ok(&s.a, &["sync"]);
    s.client.ok(&s.a, &["revert", &s.r]);
    let v = s.client.json(&s.a, &["land", "--ref", "main"]);
    assert_eq!(v["rebased"], false, "{v}");
    assert_eq!(main_f(&s), "A\n2\n3\n");
}

/// A commit below the left-out one lands; the land says which one did not,
/// and `leep revert` of the revert, landed onto a `main` that moved meanwhile
/// (a server rebase), brings the change back.
#[test]
fn a_land_names_the_member_it_left_out_and_lands_the_rest() {
    let s = setup();
    let p = pick_on_old_base(&s, true);
    let text = s.client.ok(&s.a, &["land", "--ref", "main"]);
    assert!(text.contains("Landed "), "{text}");
    assert!(
        text.contains(&format!("Skipped {}: main's history already has", &p[..12])),
        "{text}"
    );
    assert!(text.contains(&format!("`leep revert {}`", s.r)), "{text}");
    assert!(!text.contains("Nothing new landed"), "{text}");
    assert!(!text.contains("was already on main"), "{text}");
    assert_eq!(s.client.ok(&s.a, &["cat", "main", "x.txt"]), "x\n");
    assert_eq!(main_f(&s), "1\n2\n3\n");
    // The way back, onto a `main` that moved.
    s.client.ok(&s.a, &["sync"]);
    s.client.ok(&s.a, &["revert", &s.r]);
    s.client.ok(&s.b, &["sync"]);
    write(&s.b, "o.txt", "o\n");
    s.client.ok(&s.b, &["commit", "-m", "other"]);
    s.client.ok(&s.b, &["land", "--ref", "main"]);
    let v = s.client.json(&s.a, &["land", "--ref", "main"]);
    assert_eq!(v["rebased"], true, "{v}");
    assert_eq!(v["moved"], true, "{v}");
    assert_eq!(v["skipped"], serde_json::json!([]), "{v}");
    assert_eq!(main_f(&s), "A\n2\n3\n");
    assert_eq!(s.client.ok(&s.a, &["cat", "main", "o.txt"]), "o\n");
}

/// A revert that was itself reverted later no longer keeps the change out:
/// the line names no revert to undo.
#[test]
fn a_revert_reverted_since_is_not_named() {
    let s = setup();
    s.client.ok(&s.a, &["sync"]);
    s.client.ok(&s.a, &["revert", &s.r]);
    s.client.ok(&s.a, &["land", "--ref", "main"]);
    assert_eq!(main_f(&s), "A\n2\n3\n");
    let p = pick_on_old_base(&s, false);
    let v = s.client.json(&s.a, &["land", "--ref", "main"]);
    assert_eq!(v["skipped"][0]["changeset"], p.as_str(), "{v}");
    assert!(v.get("skipped_reverted_by").is_none(), "{v}");
    s.client.ok(&s.a, &["reset", "--hard", &p]);
    let text = s.client.ok(&s.a, &["land", "--ref", "main"]);
    assert!(
        text.contains("its reverts on main were reverted or repeated, so no one revert is named"),
        "{text}"
    );
    assert!(!text.contains("reverted since"), "{text}");
}

/// `cherry-pick` of a changeset the base has refuses, and names the revert
/// that keeps its change out.
#[test]
fn a_refused_pick_of_a_reverted_change_names_the_revert() {
    let s = setup();
    let out = s.client.run(&s.b, &["cherry-pick", &s.a_id]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        err.contains("is already in the history of the base"),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "{} reverted it since; `leep revert {}` brings its change back",
            &s.r[..12],
            s.r
        )),
        "{err}"
    );
}

/// The id of the working copy's base.
fn base_of(s: &Setup, wc: &Path) -> String {
    s.client.json(wc, &["log", "-n", "1"])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// `main`'s `n` newest ids, newest first.
fn main_ids(s: &Setup, n: usize) -> Vec<String> {
    s.client.json(&s.a, &["log", "-n", &n.to_string(), "main"])["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect()
}

/// `G` (adding g.txt) and `reverts` reverts of it in a chain, made locally
/// and landed together onto a `main` that moved meanwhile, so each lands
/// as a copy whose `leep.revert_of` names the local id. Returns the local
/// `G` and the copies on `main`, oldest first.
fn landed_with_reverts(s: &Setup, reverts: usize) -> (String, Vec<String>) {
    s.client.ok(&s.a, &["sync"]);
    write(&s.a, "g.txt", "g\n");
    s.client.ok(&s.a, &["commit", "-m", "G"]);
    let g = base_of(s, &s.a);
    for _ in 0..reverts {
        let last = base_of(s, &s.a);
        s.client.ok(&s.a, &["revert", &last]);
    }
    s.client.ok(&s.b, &["sync"]);
    write(&s.b, "o.txt", "o\n");
    s.client.ok(&s.b, &["commit", "-m", "other"]);
    s.client.ok(&s.b, &["land", "--ref", "main"]);
    let v = s.client.json(&s.a, &["land", "--ref", "main"]);
    assert_eq!(v["rebased"], true, "{v}");
    let mut copies = main_ids(s, reverts + 1);
    copies.reverse();
    assert!(!copies.contains(&g), "G landed as a copy");
    (g, copies)
}

/// The server's empty copy of `g` onto `g2`, which already has its change,
/// checked out in `a`: a land of it leaves it out as a copy whose original
/// landed as `g2`.
fn empty_copy(s: &Setup, g: &str, g2: &str) -> String {
    let (code, body) = post_json(
        s.server.addr,
        "/v1/rebase",
        &format!(r#"{{"changeset":"{g}","onto":"{g2}"}}"#),
    );
    assert_eq!(code, 200, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let e = v["id"].as_str().unwrap().to_string();
    s.client.ok(&s.a, &["checkout", &e]);
    e
}

/// `G` and its revert `R`, landed together as `G2` and `R2`: `R2` names
/// `G`, not `G2`. A land that leaves out an empty copy of `G` still finds
/// `R2` and names it, and a refused pick of `G2` does too.
#[test]
fn a_revert_landed_with_its_change_is_found_by_the_local_id() {
    let s = setup();
    let (g, copies) = landed_with_reverts(&s, 1);
    let (g2, r2) = (&copies[0], &copies[1]);
    let e = empty_copy(&s, &g, g2);
    let v = s.client.json(&s.a, &["land", "--ref", "main"]);
    assert_eq!(v["moved"], false, "{v}");
    assert_eq!(v["skipped"][0]["changeset"], e.as_str(), "{v}");
    assert_eq!(v["skipped"][0]["reason"], "copy_in_history", "{v}");
    assert_eq!(v["skipped"][0]["evidence"], g2.as_str(), "{v}");
    assert_eq!(
        v["skipped_reverted_by"][0]["reverted_by"],
        r2.as_str(),
        "{v}"
    );
    s.client.ok(&s.a, &["checkout", &e]);
    let text = s.client.ok(&s.a, &["land", "--ref", "main"]);
    let line = format!(
        "Skipped {}: it changes nothing, and its original landed on main as {}, which {} \
         reverted since; `leep revert {r2}` brings its change back",
        &e[..12],
        &g2[..12],
        &r2[..12]
    );
    assert!(text.contains(&line), "{text}");
    assert!(!text.contains("has no revert"), "{text}");
    // A pick of `G2` onto `main` is refused, and names `R2` too.
    s.client.ok(&s.b, &["sync"]);
    let out = s.client.run(&s.b, &["cherry-pick", g2]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        err.contains(&format!("`leep revert {r2}` brings its change back")),
        "{err}"
    );
}

/// `G`, `R` and a revert `RR` of `R`, landed together: `RR2` names `R`, not
/// `R2`, and has brought the change back. Neither the land nor a refused
/// pick names `R2` as the way back.
#[test]
fn a_revert_reverted_in_the_same_land_is_not_named() {
    let s = setup();
    let (g, copies) = landed_with_reverts(&s, 2);
    let g2 = &copies[0];
    assert_eq!(s.client.ok(&s.a, &["cat", "main", "g.txt"]), "g\n");
    let e = empty_copy(&s, &g, g2);
    let v = s.client.json(&s.a, &["land", "--ref", "main"]);
    assert_eq!(v["skipped"][0]["changeset"], e.as_str(), "{v}");
    assert!(v.get("skipped_reverted_by").is_none(), "{v}");
    s.client.ok(&s.a, &["checkout", &e]);
    let text = s.client.ok(&s.a, &["land", "--ref", "main"]);
    assert!(
        text.contains("its reverts on main were reverted or repeated, so no one revert is named"),
        "{text}"
    );
    assert!(!text.contains("leep revert"), "{text}");
    s.client.ok(&s.b, &["sync"]);
    let out = s.client.run(&s.b, &["cherry-pick", g2]);
    assert!(!out.status.success());
    assert!(!stderr(&out).contains("leep revert"), "{}", stderr(&out));
}

/// A revert of the copy `G2` and one of the original `G` are both on
/// `main`: reverting either alone does not bring the change back, so
/// neither is named.
#[test]
fn a_revert_of_the_copy_and_one_of_the_original_are_not_named() {
    let s = setup();
    let (g, copies) = landed_with_reverts(&s, 0);
    let g2 = &copies[0];
    // `b` reverts the copy.
    s.client.ok(&s.b, &["sync"]);
    s.client.ok(&s.b, &["revert", g2]);
    s.client.ok(&s.b, &["land", "--ref", "main"]);
    // `a` reverts its own `G`, on top of it, and lands that too.
    s.client.ok(&s.a, &["checkout", &g]);
    s.client.ok(&s.a, &["revert", &g]);
    let v = s.client.json(&s.a, &["land", "--ref", "main"]);
    assert_eq!(v["status"], "landed", "{v}");
    assert_eq!(s.client.ok(&s.a, &["cat", "main", "f.txt"]), "1\n2\n3\n");
    let e = empty_copy(&s, &g, g2);
    let text = s.client.ok(&s.a, &["land", "--ref", "main"]);
    assert!(
        text.contains(&format!("Skipped {}: it changes nothing", &e[..12])),
        "{text}"
    );
    assert!(
        text.contains("its reverts on main were reverted or repeated, so no one revert is named"),
        "{text}"
    );
    assert!(!text.contains("leep revert"), "{text}");
}

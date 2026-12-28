//! A conflict where one side moved a file unchanged and the other changed
//! it is followed: the change is written at the new path and the old one is
//! gone (ADR 0147, step 2). Only where nothing else could have been meant.
//! Against the mock server, which names exact moves as the real one does.

mod common;

use std::fs;
use std::process::{Command, Output};

use common::Mock;
use leep_core::{ChangesetId, FileKind};
use serde_json::Value;

const REG: FileKind = FileKind::Regular;
const TEXT: &str = "one\ntwo\nthree\nfour\nfive\nsix\n";
const EDITED: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";

struct Wc {
    url: String,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Wc {
    fn new(mock: &Mock) -> Wc {
        let wc = Wc {
            url: mock.url.clone(),
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
        };
        ok(&wc.run(&["init"]));
        wc
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.dir.path())
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_PAGER", "")
            .env("LEEP_AUTHOR", "tester")
            .arg("--server")
            .arg(&self.url)
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> (Option<i32>, Value) {
        let mut all = vec!["--json"];
        all.extend(args);
        let out = self.run(&all);
        let v = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{args:?}: not JSON ({e}): {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code(), v)
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.dir.path().join(rel)
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.path(rel)).unwrap()
    }

    fn has(&self, rel: &str) -> bool {
        self.path(rel).exists()
    }

    fn write(&self, rel: &str, body: &str) {
        if let Some(d) = self.path(rel).parent() {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(self.path(rel), body).unwrap();
    }

    fn mv(&self, from: &str, to: &str) {
        if let Some(d) = self.path(to).parent() {
            fs::create_dir_all(d).unwrap();
        }
        fs::rename(self.path(from), self.path(to)).unwrap();
    }

    fn commit(&self, msg: &str) {
        ok(&self.run(&["commit", "-m", msg]));
    }

    fn conflicted_paths(&self) -> Vec<String> {
        let (_, st) = self.json(&["status"]);
        st["changes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["status"] == "conflicted")
            .map(|e| e["path"].as_str().unwrap().to_string())
            .collect()
    }
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn seeded() -> (Mock, ChangesetId) {
    let mock = Mock::start();
    mock.data.lock().unwrap().plain_delete_conflicts = true;
    let base = mock.seed(None, &[("a.txt", TEXT, REG), ("m.txt", "m\n", REG)], &[]);
    (mock, base)
}

fn file_at(mock: &Mock, id: ChangesetId, path: &str) -> Option<String> {
    let d = mock.data.lock().unwrap();
    let f = d.files[&id].get(path)?;
    Some(String::from_utf8(d.blobs[&f.content].to_vec()).unwrap())
}

fn followed(v: &Value) -> Vec<(String, String)> {
    v["followed"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|f| {
                    (
                        f["path"].as_str().unwrap().to_string(),
                        f["to"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A merge into a branch that moved the file, of a main that changed it:
/// main's change goes to the new path, nothing is left to resolve, and the
/// commit records the new path changed and the old one gone.
#[test]
fn a_merge_follows_your_move() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/mv"]));
    wc.mv("a.txt", "b.txt");
    wc.commit("move a");
    ok(&wc.run(&["land"]));
    mock.seed(Some(base), &[("a.txt", EDITED, REG)], &[]);

    let (code, v) = wc.json(&["merge", "main"]);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(v["status"], "conflicts", "{v}");
    assert_eq!(v["conflicts"], serde_json::json!([]), "{v}");
    assert_eq!(v["unmerged"], serde_json::json!([]), "{v}");
    assert_eq!(followed(&v), [("a.txt".into(), "b.txt".into())], "{v}");
    assert_eq!(v["conflicted_count"], 0, "{v}");
    assert_eq!(wc.read("b.txt"), EDITED);
    assert!(!wc.has("a.txt"));
    assert!(wc.conflicted_paths().is_empty());

    let id: ChangesetId = ok(&wc.run(&["commit", "-m", "merge main"]))
        .trim()
        .parse()
        .unwrap();
    assert_eq!(file_at(&mock, id, "b.txt").as_deref(), Some(EDITED));
    assert_eq!(file_at(&mock, id, "a.txt"), None);
}

/// The text names the follow and says what is left: nothing but a check.
#[test]
fn the_text_says_where_the_change_went() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/mv"]));
    wc.mv("a.txt", "b.txt");
    wc.commit("move a");
    ok(&wc.run(&["land"]));
    let main = mock.seed(Some(base), &[("a.txt", EDITED, REG)], &[]);
    let out = wc.run(&["merge", "main"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out));
    let all = text(&out);
    let short = &main.to_string()[..12];
    assert!(
        all.contains(&format!(
            "  F a.txt -> b.txt (renamed to b.txt on your side; {short} (merging)'s change is \
             written there; check it)"
        )),
        "{all}"
    );
    assert!(
        all.contains(&format!(
            "Merged {short} without conflicts left: 1 file followed to where it was moved"
        )),
        "{all}"
    );
    assert!(!all.contains("Cannot"), "{all}");
    assert!(
        all.contains("Nothing is left to resolve: check b.txt, then `leep commit`"),
        "{all}"
    );
}

/// The other way round: main moved the file, the branch changed it; the
/// branch's change goes to main's new path.
#[test]
fn a_merge_follows_their_move() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/edit"]));
    wc.write("a.txt", EDITED);
    wc.commit("edit a");
    ok(&wc.run(&["land"]));
    mock.seed(Some(base), &[("b.txt", TEXT, REG)], &["a.txt"]);
    let (code, v) = wc.json(&["merge", "main"]);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(followed(&v), [("a.txt".into(), "b.txt".into())], "{v}");
    assert_eq!(wc.read("b.txt"), EDITED);
    assert!(!wc.has("a.txt"));
}

/// An abort after a follow puts both paths back.
#[test]
fn an_abort_undoes_a_follow() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/mv"]));
    wc.mv("a.txt", "b.txt");
    wc.commit("move a");
    ok(&wc.run(&["land"]));
    mock.seed(Some(base), &[("a.txt", EDITED, REG)], &[]);
    let (code, _) = wc.json(&["merge", "main"]);
    assert_eq!(code, Some(5));
    // What the follow wrote is the merge's own: put back without a copy,
    // and not called discarded.
    let out = wc.run(&["merge", "--abort"]);
    ok(&out);
    let out = text(&out);
    assert!(out.contains("(nothing of yours discarded)"), "{out}");
    assert!(
        out.contains("held only what the merge wrote: b.txt"),
        "{out}"
    );
    assert!(!out.contains("leep saved"), "{out}");
    assert_eq!(wc.read("b.txt"), TEXT);
    assert!(!wc.has("a.txt"));
    assert!(ok(&wc.run(&["status"])).contains("nothing to commit"));
    // An edit made at the new path after the follow is kept (ADR 0146).
    let (code, _) = wc.json(&["merge", "main"]);
    assert_eq!(code, Some(5));
    wc.write("b.txt", "checked and changed\n");
    let out = wc.run(&["merge", "--abort"]);
    ok(&out);
    let out = text(&out);
    assert!(out.contains("(1 change discarded: b.txt)"), "{out}");
    assert!(out.contains("leep saved restore 1"), "{out}");
    assert_eq!(wc.read("b.txt"), TEXT);
    ok(&wc.run(&["saved", "restore", "1"]));
    assert_eq!(wc.read("b.txt"), "checked and changed\n");
}

/// A land whose stack moved the file, onto a main that changed it: the
/// resolution has main's change at the new path; once committed and
/// landed, main has b.txt changed and no a.txt.
#[test]
fn a_land_follows_and_lands_the_new_path() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    wc.mv("a.txt", "b.txt");
    wc.commit("move a");
    mock.seed(Some(base), &[("a.txt", EDITED, REG)], &[]);
    let (code, v) = wc.json(&["land"]);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(followed(&v), [("a.txt".into(), "b.txt".into())], "{v}");
    assert_eq!(v["conflicts"], serde_json::json!([]), "{v}");
    assert_eq!(wc.read("b.txt"), EDITED);
    assert!(!wc.has("a.txt"));
    ok(&wc.run(&["commit", "-m", "move a"]));
    ok(&wc.run(&["land"]));
    let main = mock.data.lock().unwrap().refs["main"];
    assert_eq!(file_at(&mock, main, "b.txt").as_deref(), Some(EDITED));
    assert_eq!(file_at(&mock, main, "a.txt"), None);
}

/// A sync carries an uncommitted change to where main moved the file and
/// ends with exit 0, naming the follow.
#[test]
fn a_sync_follows_and_ends() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    wc.write("a.txt", EDITED);
    mock.seed(Some(base), &[("b.txt", TEXT, REG)], &["a.txt"]);
    let (code, v) = wc.json(&["sync"]);
    assert_eq!(code, Some(0), "{v}");
    assert_eq!(followed(&v), [("a.txt".into(), "b.txt".into())], "{v}");
    assert_eq!(wc.read("b.txt"), EDITED);
    assert!(!wc.has("a.txt"));
    assert!(v.get("conflicted_count").is_none(), "{v}");
    // Undone as CLI.md says: the file back from the snapshot at its old
    // path, and the new path as main has it.
    let snapshot = v["snapshot"].as_str().unwrap();
    ok(&wc.run(&["restore", "--source", snapshot, "a.txt"]));
    ok(&wc.run(&["restore", "b.txt"]));
    assert_eq!(wc.read("a.txt"), EDITED);
    assert_eq!(wc.read("b.txt"), TEXT);
}

/// A new file of yours at the new path: the sync carries it like any
/// other change, so the new path is a conflict of its own and the move is
/// not followed; your file is in the markers and your edit stays.
#[test]
fn a_sync_does_not_follow_onto_your_own_file() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    wc.write("a.txt", EDITED);
    wc.write("b.txt", "my own b\n");
    mock.seed(Some(base), &[("b.txt", TEXT, REG)], &["a.txt"]);
    let (code, v) = wc.json(&["sync"]);
    assert_eq!(code, Some(5), "{v}");
    assert!(v.get("followed").is_none(), "{v}");
    assert!(wc.read("b.txt").contains("my own b\n"));
    assert_eq!(wc.read("a.txt"), EDITED);
}

/// An uncommitted edit at the new path when a stash is applied: the
/// stash's guards see the write there as any other, and nothing of yours
/// is written over.
#[test]
fn a_stash_apply_does_not_write_over_an_edit_at_the_new_path() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    wc.write("a.txt", EDITED);
    ok(&wc.run(&["stash", "push"]));
    mock.seed(Some(base), &[("b.txt", TEXT, REG)], &["a.txt"]);
    ok(&wc.run(&["sync"]));
    wc.write("b.txt", "my own b\n");
    let out = wc.run(&["stash", "apply"]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(wc.read("b.txt"), "my own b\n", "{}", text(&out));
    assert!(!wc.has("a.txt"));
}

/// A stash popped after main moved the file: applied at the new path with
/// exit 0, and the stash kept, as its change went to another file.
#[test]
fn a_stash_pop_follows_and_keeps_the_stash() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    wc.write("a.txt", EDITED);
    ok(&wc.run(&["stash", "push"]));
    mock.seed(Some(base), &[("b.txt", TEXT, REG)], &["a.txt"]);
    ok(&wc.run(&["sync"]));
    let out = wc.run(&["stash", "pop"]);
    let all = text(&out);
    assert_eq!(out.status.code(), Some(0), "{all}");
    assert!(all.contains("F a.txt -> b.txt"), "{all}");
    assert!(all.contains("The stash was kept"), "{all}");
    assert_eq!(wc.read("b.txt"), EDITED);
    assert!(!wc.has("a.txt"));
    let list = ok(&wc.run(&["stash", "list"]));
    assert!(!list.trim().is_empty(), "{list}");
}

/// A cherry-pick of a change to a file the working copy moved.
#[test]
fn a_cherry_pick_follows() {
    let (mock, base) = seeded();
    let picked = mock.seed_on("review/e", Some(base), &[("a.txt", EDITED, REG)], &[]);
    let wc = Wc::new(&mock);
    wc.mv("a.txt", "b.txt");
    wc.commit("move a");
    ok(&wc.run(&["land"]));
    let (code, v) = wc.json(&["cherry-pick", &picked.to_string()]);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(followed(&v), [("a.txt".into(), "b.txt".into())], "{v}");
    assert_eq!(wc.read("b.txt"), EDITED);
}

/// When every conflict was followed, the first lines of a land and a
/// cherry-pick say what happened, not that they cannot.
#[test]
fn the_text_of_a_land_and_a_pick_says_what_happened() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    wc.mv("a.txt", "b.txt");
    wc.commit("move a");
    mock.seed(Some(base), &[("a.txt", EDITED, REG)], &[]);
    let out = wc.run(&["land"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out));
    let all = text(&out);
    assert!(
        all.contains("Not landed yet: 1 file followed to where it was moved, to check first"),
        "{all}"
    );
    assert!(!all.contains("Cannot"), "{all}");

    let (mock, base) = seeded();
    let picked = mock.seed_on("review/e", Some(base), &[("a.txt", EDITED, REG)], &[]);
    let wc = Wc::new(&mock);
    wc.mv("a.txt", "b.txt");
    wc.commit("move a");
    ok(&wc.run(&["land"]));
    let out = wc.run(&["cherry-pick", &picked.to_string()]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out));
    let all = text(&out);
    let short = &picked.to_string()[..12];
    assert!(
        all.contains(&format!(
            "Cherry-picked {short} (\"seed\") without conflicts left: 1 file followed to where \
             it was moved"
        )),
        "{all}"
    );
    assert!(!all.contains("Cannot"), "{all}");
}

/// Main moved the file into a folder of its old name: the file goes and the
/// folder comes, with the change in it.
#[test]
fn a_move_into_a_folder_of_the_old_name_is_followed() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/edit"]));
    wc.write("a.txt", EDITED);
    wc.commit("edit a");
    ok(&wc.run(&["land"]));
    mock.seed(Some(base), &[("a.txt/b.txt", TEXT, REG)], &["a.txt"]);
    let (code, v) = wc.json(&["merge", "main"]);
    assert_eq!(code, Some(5), "{v}");
    assert_eq!(
        followed(&v),
        [("a.txt".into(), "a.txt/b.txt".into())],
        "{v}"
    );
    assert_eq!(wc.read("a.txt/b.txt"), EDITED);
    let id: ChangesetId = ok(&wc.run(&["commit", "-m", "merge main"]))
        .trim()
        .parse()
        .unwrap();
    assert_eq!(file_at(&mock, id, "a.txt/b.txt").as_deref(), Some(EDITED));
    assert_eq!(file_at(&mock, id, "a.txt"), None);
}

/// Not followed where the change could go to the wrong file unseen: the
/// conflict is named as before.
fn not_followed(seed_main: impl FnOnce(&Mock, ChangesetId), files: &[(&str, &str)]) {
    let mock = Mock::start();
    mock.data.lock().unwrap().plain_delete_conflicts = true;
    let seed: Vec<(&str, &str, FileKind)> = files.iter().map(|(p, t)| (*p, *t, REG)).collect();
    let base = mock.seed(None, &seed, &[]);
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/edit"]));
    for (p, _) in files {
        wc.write(p, "changed here\n");
    }
    wc.commit("edit");
    ok(&wc.run(&["land"]));
    seed_main(&mock, base);
    let (code, v) = wc.json(&["merge", "main"]);
    assert_eq!(code, Some(5), "{v}");
    assert!(v.get("followed").is_none(), "{v}");
    assert!(
        v["unmerged"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "a.txt"),
        "{v}"
    );
}

#[test]
fn a_move_with_a_copy_beside_it_is_not_followed() {
    not_followed(
        |mock, base| {
            mock.seed(
                Some(base),
                &[("b.txt", TEXT, REG), ("c.txt", TEXT, REG)],
                &["a.txt"],
            );
        },
        &[("a.txt", TEXT)],
    );
}

#[test]
fn an_empty_file_moved_is_not_followed() {
    not_followed(
        |mock, base| {
            mock.seed(Some(base), &[("pkg/__init__.py", "", REG)], &["a.txt"]);
        },
        &[("a.txt", "")],
    );
}

#[test]
fn two_conflicts_naming_one_path_are_not_followed() {
    not_followed(
        |mock, base| {
            mock.seed(Some(base), &[("b.txt", TEXT, REG)], &["a.txt", "c.txt"]);
        },
        &[("a.txt", TEXT), ("c.txt", TEXT)],
    );
}

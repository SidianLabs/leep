//! Conflicts where one side moved a file and the other changed it name the
//! new path, and a plain `leep resolve` does not drop the change while the
//! path still holds what the operation left there (ADR 0147). Against the
//! mock server, which names exact moves as the real server does; here it
//! names them as similar ones, which are named and not followed (an exact
//! move is followed: tests/follow_renames.rs).

mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::{ChangesetId, FileKind};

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
            .arg("--server")
            .arg(&self.url)
            .args(args)
            .output()
            .unwrap()
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.dir.path().join(rel)
    }

    fn write(&self, rel: &str, body: &str) {
        fs::write(self.path(rel), body).unwrap();
    }

    fn mv(&self, from: &str, to: &str) {
        fs::rename(self.path(from), self.path(to)).unwrap();
    }

    fn commit(&self, msg: &str) {
        ok(&self.run(&["commit", "-m", msg]));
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

/// Exit 5, and stdout with stderr.
fn conflicted(out: &Output) -> String {
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(5), "{all}");
    all
}

/// The `  C PATH (...)` line of `path`.
fn line<'a>(out: &'a str, path: &str) -> &'a str {
    let head = format!("C {path} (");
    out.lines()
        .find(|l| l.trim_start().starts_with(&head))
        .unwrap_or_else(|| panic!("no conflict line for {path} in:\n{out}"))
}

fn short(id: ChangesetId) -> String {
    id.to_string()[..12].to_string()
}

fn seeded() -> (Mock, ChangesetId) {
    let mock = Mock::start();
    mock.data.lock().unwrap().plain_delete_conflicts = true;
    mock.data.lock().unwrap().renames_similar = true;
    let base = mock.seed(None, &[("a.txt", TEXT, REG), ("m.txt", "m\n", REG)], &[]);
    (mock, base)
}

/// A merge into a branch that moved the file, of a main that changed it:
/// the line names the new path on your side, and a plain resolve refuses
/// while the path is still gone, until something is written there.
#[test]
fn a_merge_names_your_move_and_plain_resolve_keeps_the_change() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/mv"]));
    wc.mv("a.txt", "b.txt");
    wc.commit("move a");
    ok(&wc.run(&["land"]));
    let main = mock.seed(Some(base), &[("a.txt", EDITED, REG)], &[]);

    let out = conflicted(&wc.run(&["merge", "main"]));
    let l = line(&out, "a.txt");
    assert!(
        l.contains(&format!(
            "renamed to b.txt on your side, 90% similar; {} (merging) changed it, and that change is not in b.txt",
            short(main)
        )),
        "{l}"
    );
    assert!(
        l.contains("(`leep resolve --into b.txt a.txt` merges it there)"),
        "{l}"
    );
    assert!(l.contains("no text merge: kept your version"), "{l}");
    let st = ok(&wc.run(&["status"]));
    assert!(
        line(&st, "a.txt").contains("renamed to b.txt on your side"),
        "{st}"
    );

    let forced = conflicted(&wc.run(&["resolve", "--force", "a.txt"]));
    assert!(
        forced.contains("`--force` does not get past this"),
        "{forced}"
    );
    let refused = conflicted(&wc.run(&["resolve", "a.txt"]));
    assert!(refused.contains("nothing was marked resolved"), "{refused}");
    assert!(
        refused.contains("`leep resolve --theirs a.txt` writes the changed version here")
            && refused.contains("`leep resolve --ours a.txt` keeps it deleted"),
        "{refused}"
    );
    let json: serde_json::Value =
        serde_json::from_str(&ok(&wc.run(&["--json", "status"]))).unwrap();
    let changes = json["changes"].as_array().unwrap();
    assert!(
        changes
            .iter()
            .any(|c| c["path"] == "a.txt" && c["status"] == "conflicted"),
        "still listed: {json}"
    );

    // Writing something at the path is a choice: plain resolve takes it.
    wc.write("a.txt", EDITED);
    ok(&wc.run(&["resolve", "a.txt"]));
}

/// The other way round: main moved the file, the branch changed it. The
/// change is still at the old path; a plain resolve refuses until the file
/// is deleted (or changed). A refusal marks none of the named files.
#[test]
fn a_merge_names_their_move_and_a_refusal_marks_nothing() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    ok(&wc.run(&["switch", "-c", "review/edit"]));
    wc.write("a.txt", EDITED);
    wc.write("m.txt", "mine\n");
    wc.commit("edit a and m");
    ok(&wc.run(&["land"]));
    let main = mock.seed(
        Some(base),
        &[("b.txt", TEXT, REG), ("m.txt", "theirs\n", REG)],
        &["a.txt"],
    );

    let out = conflicted(&wc.run(&["merge", "main"]));
    let l = line(&out, "a.txt");
    assert!(
        l.contains(&format!(
            "renamed to b.txt on {} (merging), 90% similar; you changed it, and that change is not in b.txt",
            short(main)
        )),
        "{l}"
    );
    // m.txt has markers; settle them, then ask for both.
    wc.write("m.txt", "settled\n");
    let refused = conflicted(&wc.run(&["resolve", "a.txt", "m.txt"]));
    assert!(
        refused.contains("nothing was marked resolved, nor the other file named"),
        "{refused}"
    );
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(wc.path(".leep/state.json")).unwrap()).unwrap();
    assert_eq!(state["unresolved"], serde_json::json!(["a.txt"]), "{state}");
    assert_eq!(state["conflicts"], serde_json::json!(["m.txt"]), "{state}");

    // Deleting the old path, once its change is moved, is a choice too.
    fs::remove_file(wc.path("a.txt")).unwrap();
    wc.write("b.txt", EDITED);
    ok(&wc.run(&["resolve", "a.txt", "m.txt"]));
    ok(&wc.run(&["commit", "-m", "merged"]));
}

/// A land conflict names the target on the ref's side, in text and in
/// `--json`, which carries the server's field as it came.
#[test]
fn a_land_names_the_move_on_the_ref() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    let json_wc = Wc::new(&mock);
    for w in [&wc, &json_wc] {
        w.write("a.txt", EDITED);
        w.commit("edit a");
    }
    mock.seed(Some(base), &[("b.txt", TEXT, REG)], &["a.txt"]);

    let out = conflicted(&wc.run(&["land"]));
    let l = line(&out, "a.txt");
    assert!(
        l.contains(
            "renamed to b.txt on main (landed), 90% similar; you changed it, and that change is not in b.txt"
        ),
        "{l}"
    );
    let out = json_wc.run(&["--json", "land"]);
    assert_eq!(out.status.code(), Some(5));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let c = &v["conflicts"][0];
    assert_eq!(c["path"], "a.txt");
    assert_eq!(c["renamed"]["to"], "b.txt");
    assert_eq!(c["renamed"]["exact"], false);
    assert!(c["ours"].is_null(), "{v}");
}

/// `stash pop` onto a base that moved the file: the stash changed it.
#[test]
fn a_stash_names_the_move_on_the_base() {
    let (mock, base) = seeded();
    let wc = Wc::new(&mock);
    wc.write("a.txt", EDITED);
    ok(&wc.run(&["stash"]));
    mock.seed(Some(base), &[("b.txt", TEXT, REG)], &["a.txt"]);
    ok(&wc.run(&["sync"]));
    let out = conflicted(&wc.run(&["stash", "pop"]));
    let l = line(&out, "a.txt");
    assert!(l.contains("renamed to b.txt on "), "{l}");
    assert!(l.contains("that change is not in b.txt"), "{l}");
    // The stash changed it, so the stash is the side named as changing it,
    // and the move is on the working copy's side.
    let sides = l.split("renamed to b.txt on ").nth(1).unwrap();
    let (mover, rest) = sides.split_once("; ").unwrap();
    let changer = rest.split(" changed it").next().unwrap();
    assert!(!mover.contains("stash"), "{l}");
    assert!(changer.contains("stash"), "{l}");
    let refused = conflicted(&wc.run(&["resolve", "a.txt"]));
    assert!(refused.contains("nothing was marked resolved"), "{refused}");
}

/// `cherry-pick` of a change to a file the working copy's base moved.
#[test]
fn a_cherry_pick_names_your_move() {
    let (mock, base) = seeded();
    let picked = mock.seed_on("review/e", Some(base), &[("a.txt", EDITED, REG)], &[]);
    mock.seed(Some(base), &[("b.txt", TEXT, REG)], &["a.txt"]);
    let wc = Wc::new(&mock);
    let out = conflicted(&wc.run(&["cherry-pick", &picked.to_string()]));
    let l = line(&out, "a.txt");
    assert!(
        l.contains("renamed to b.txt on your side, 90% similar; "),
        "{l}"
    );
    assert!(l.contains(&short(picked)), "{l}");
    assert!(!Path::new(&wc.path("a.txt")).exists());
    let refused = conflicted(&wc.run(&["resolve", "a.txt"]));
    assert!(refused.contains("keeps it deleted"), "{refused}");
    ok(&wc.run(&["resolve", "--ours", "a.txt"]));
}

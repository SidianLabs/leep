//! Commands say what they did where it is easy to miss: a new branch
//! stacked on the ref the working copy is on, a working copy or a land
//! that starts a ref with no history in common with `main`, and the
//! revision a search's pages are read from.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

const REG: FileKind = FileKind::Regular;

fn leep(home: &Path, dir: &Path, url: &str, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("APPDATA", home.join("config"))
        .env("LEEP_CACHE_DIR", home.join("cache"))
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1")
        .args(["--server", url])
        .args(args)
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

struct Run<'a> {
    home: &'a Path,
    url: &'a str,
}

impl Run<'_> {
    fn ok(&self, dir: &Path, args: &[&str]) -> (String, String) {
        let out = leep(self.home, dir, self.url, args);
        assert!(
            out.status.success(),
            "{args:?}: {}{}",
            text(&out.stdout),
            text(&out.stderr)
        );
        (text(&out.stdout), text(&out.stderr))
    }
}

#[test]
fn a_switch_c_off_another_ref_says_it_is_stacked() {
    let mock = Mock::start();
    let base = mock.seed(None, &[("a.txt", "a\n", REG)], &[]);
    mock.seed_on("review/a", Some(base), &[("a.txt", "a2\n", REG)], &[]);
    let home = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let r = Run {
        home: home.path(),
        url: &mock.url,
    };
    r.ok(wc.path(), &["init", "--ref", "review/a", "."]);
    let (_, err) = r.ok(wc.path(), &["switch", "-c", "review/b"]);
    assert!(
        err.contains(
            "note: review/b starts at this working copy's base, on review/a, so it is stacked \
             on review/a; to start from main instead: `leep switch review/a`, `leep branch -d \
             review/b`, then `leep switch -c review/b main`"
        ),
        "{err}"
    );
    let (out, _) = r.ok(wc.path(), &["--json", "switch", "-c", "review/c"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["stacked_on"], "review/b", "{v}");
    // A start named, or a copy on main: nothing.
    let (out, err) = r.ok(wc.path(), &["switch", "-c", "review/d", "main"]);
    assert!(!err.contains("stacked"), "{out}{err}");
    r.ok(wc.path(), &["switch", "main"]);
    let (_, err) = r.ok(wc.path(), &["switch", "-c", "review/e"]);
    assert!(!err.contains("stacked"), "{err}");
}

/// Where the trunk has another name than `main`, there is no `main` to
/// start from: nothing is said, and `--json` has no `stacked_on`.
#[test]
fn without_main_a_switch_c_says_nothing_of_a_stack() {
    let mock = Mock::start();
    let base = mock.seed_on("trunk", None, &[("a.txt", "a\n", REG)], &[]);
    mock.seed_on("review/a", Some(base), &[("a.txt", "a2\n", REG)], &[]);
    let home = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let r = Run {
        home: home.path(),
        url: &mock.url,
    };
    r.ok(wc.path(), &["init", "--ref", "review/a", "."]);
    let (_, err) = r.ok(wc.path(), &["switch", "-c", "review/b"]);
    assert!(!err.contains("stacked"), "{err}");
    let (out, _) = r.ok(wc.path(), &["--json", "switch", "-c", "review/c"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(v.get("stacked_on").is_none(), "{v}");
}

/// `init --ref NEW` while `main` has a head warns that the copy is empty
/// and unrelated to `main`, and names commands that work in it; `land --create` of
/// what was committed there says it once more. An empty repository, or
/// `init` of `main`, says nothing of it.
#[test]
fn a_new_ref_with_no_history_in_common_is_warned_of_twice() {
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "a\n", REG)], &[]);
    let home = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let r = Run {
        home: home.path(),
        url: &mock.url,
    };
    let usual = "To start the branch from main instead, run here `leep switch main`, then \
                 `leep switch -c review/new`";
    let (out, err) = r.ok(wc.path(), &["init", "--ref", "review/new", "."]);
    assert!(out.contains("ref review/new does not exist yet"), "{out}");
    assert!(
        err.contains(
            "warning: this working copy is empty: ref review/new does not exist yet, and what \
             is committed here will have no history in common with main."
        ),
        "{err}"
    );
    assert!(err.contains(usual), "{err}");
    std::fs::write(wc.path().join("b.txt"), "b\n").unwrap();
    r.ok(wc.path(), &["commit", "-m", "alone"]);
    let (_, err) = r.ok(wc.path(), &["land", "--create"]);
    assert!(
        err.contains("has no history in common with main, so review/new will hold only the files committed in this working copy, none of main's. (Next time, a branch made with `leep switch -c NAME` in a working copy of main starts from main.)"),
        "{err}"
    );
    // Once the ref exists, a land says nothing of it.
    std::fs::write(wc.path().join("c.txt"), "c\n").unwrap();
    r.ok(wc.path(), &["commit", "-m", "more"]);
    let (_, err) = r.ok(wc.path(), &["land", "--create"]);
    assert!(!err.contains("in common"), "{err}");
    // `--json` carries the init warning, and the commands it names work
    // in the copy it was printed for.
    let wc2 = tempfile::tempdir().unwrap();
    let (out, _) = r.ok(wc2.path(), &["--json", "init", "--ref", "review/two", "."]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(
        v["warning"]
            .as_str()
            .unwrap()
            .contains("no history in common with main"),
        "{v}"
    );
    r.ok(wc2.path(), &["switch", "main"]);
    r.ok(wc2.path(), &["switch", "-c", "review/two"]);
    let refs = mock.data.lock().unwrap().refs.clone();
    assert_eq!(refs.get("review/two"), refs.get("main"));
    assert_eq!(
        std::fs::read_to_string(wc2.path().join("a.txt")).unwrap(),
        "a\n"
    );

    // An empty repository: nothing new.
    let empty = Mock::start();
    let wc3 = tempfile::tempdir().unwrap();
    let r = Run {
        home: home.path(),
        url: &empty.url,
    };
    let (_, err) = r.ok(wc3.path(), &["init", "--ref", "review/first", "."]);
    assert!(!err.contains("in common"), "{err}");
    std::fs::write(wc3.path().join("a.txt"), "a\n").unwrap();
    r.ok(wc3.path(), &["commit", "-m", "first"]);
    let (_, err) = r.ok(wc3.path(), &["land", "--create"]);
    assert!(!err.contains("in common"), "{err}");
}

/// `search --json` names the full id it searched, so a later page can be
/// asked of the same revision while the ref moves.
#[test]
fn search_json_names_the_revision_searched() {
    let mock = Mock::start();
    let head = mock.seed(None, &[("a.txt", "needle\n", REG)], &[]);
    let home = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let r = Run {
        home: home.path(),
        url: &mock.url,
    };
    r.ok(wc.path(), &["init", "."]);
    let (out, _) = r.ok(wc.path(), &["--json", "search", "needle"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["rev"], head.to_string(), "{v}");
    assert_eq!(v["matches"].as_array().unwrap().len(), 1, "{v}");
}

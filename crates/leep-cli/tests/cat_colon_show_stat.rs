//! `leep cat REV:PATH`, read as `leep cat REV PATH` when the whole
//! argument is not a revision, and `leep show --stat`, which prints what
//! `leep diff REV --stat` prints after the header.

mod common;

use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;
use serde_json::Value;

const REG: FileKind = FileKind::Regular;

struct Env {
    url: String,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Env {
    fn new(mock: &Mock) -> Env {
        Env {
            url: mock.url.clone(),
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
        }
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
            .env("NO_COLOR", "1")
            .arg("--server")
            .arg(&self.url)
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend(args);
        let out = self.run(&all);
        assert!(out.status.success(), "{args:?}: {}", text(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn stdout(out: &Output) -> String {
    assert!(out.status.success(), "{}", text(out));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn seeded() -> (Mock, Env, String) {
    seeded_with(true)
}

/// [`seeded`], with `dir/a:b.txt` only when `colon`: a test that checks
/// main out (`leep init`) goes without it, since Windows refuses to write
/// that name. The tests that read it need no working copy, so it stays
/// covered on every system.
fn seeded_with(colon: bool) -> (Mock, Env, String) {
    let mock = Mock::start();
    let base = mock.seed(None, &[("a.txt", "one\ntwo\n", REG)], &[]);
    let mut files = vec![
        ("a.txt", "one\ntwo\nthree\n", REG),
        ("x~y.txt", "tilde\n", REG),
        ("x^y.txt", "caret\n", REG),
        ("x@{1}.txt", "reflog\n", REG),
    ];
    if colon {
        files.push(("dir/a:b.txt", "colon\n", REG));
    }
    let id = mock.seed(Some(base), &files, &[]);
    let env = Env::new(&mock);
    (mock, env, id.to_string())
}

/// REV:PATH reads what REV PATH reads, with a ref, an id prefix and a path
/// that holds a colon.
#[test]
fn rev_colon_path_reads_the_file() {
    let (_mock, env, id) = seeded();
    let two = stdout(&env.run(&["cat", "main", "a.txt"]));
    assert_eq!(two, "one\ntwo\nthree\n");
    assert_eq!(stdout(&env.run(&["cat", "main:a.txt"])), two);
    assert_eq!(
        stdout(&env.run(&["cat", &format!("{}:a.txt", &id[..8])])),
        two
    );
    assert_eq!(stdout(&env.run(&["cat", "main:dir/a:b.txt"])), "colon\n");
    assert_eq!(stdout(&env.run(&["cat", "main", "dir/a:b.txt"])), "colon\n");
}

/// A revision with a suffix before the colon, and a path holding `~`, `^`
/// or `@{`, which the server refuses as a revision (400) before the split.
#[test]
fn suffixes_and_revision_characters_in_the_path_split() {
    let (_mock, env, _) = seeded_with(false);
    for (arg, want) in [
        ("main~1:a.txt", "one\ntwo\n"),
        ("main^:a.txt", "one\ntwo\n"),
        ("main^1~0:a.txt", "one\ntwo\n"),
        ("main:x~y.txt", "tilde\n"),
        ("main:x^y.txt", "caret\n"),
        ("main:x@{1}.txt", "reflog\n"),
        ("main~0:x~y.txt", "tilde\n"),
    ] {
        assert_eq!(stdout(&env.run(&["cat", arg])), want, "{arg}");
    }
    // `@~1` in a working copy whose base is main.
    stdout(&env.run(&["init"]));
    assert_eq!(stdout(&env.run(&["cat", "@~1:a.txt"])), "one\ntwo\n");
    assert_eq!(stdout(&env.run(&["cat", "@:x^y.txt"])), "caret\n");
}

/// A bad suffix before the colon is the error of REV alone, and so is
/// `@~1` outside a working copy.
#[test]
fn a_bad_revision_before_the_colon_is_named_alone() {
    let (_mock, env, _) = seeded();
    let out = env.run(&["cat", "main~x:a.txt"]);
    let alone = env.run(&["cat", "main~x", "a.txt"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("\"main~x\""), "{}", text(&out));
    assert!(!text(&out).contains("main~x:a.txt"), "{}", text(&out));
    assert_eq!(out.status.code(), alone.status.code(), "{}", text(&alone));

    for arg in ["@~1:a.txt", "@:a.txt"] {
        let out = env.run(&["cat", arg]);
        let alone = env.run(&["cat", &arg[..arg.find(':').unwrap()], "a.txt"]);
        assert!(!out.status.success(), "{arg}: {}", text(&out));
        assert_eq!(
            out.status.code(),
            alone.status.code(),
            "{arg}: {}",
            text(&out)
        );
        assert!(
            text(&out).contains("`@` names nothing yet"),
            "{arg}: {}",
            text(&out)
        );
        assert!(!text(&out).contains(arg), "{arg}: {}", text(&out));
    }
}

/// A path missing at the revision gives the error of the two-argument form.
#[test]
fn a_missing_path_fails_as_with_two_arguments() {
    let (_mock, env, _) = seeded();
    let two = env.run(&["cat", "main", "nope.txt"]);
    let one = env.run(&["cat", "main:nope.txt"]);
    assert!(!two.status.success(), "{}", text(&two));
    assert_eq!(one.status.code(), two.status.code(), "{}", text(&one));
    let said = |o: &Output| -> String {
        text(o)
            .lines()
            .filter(|l| !l.starts_with("request id:"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(said(&one), said(&two));
}

/// An empty side, a second argument with the colon form, and no path at
/// all are refused, each saying what to write.
#[test]
fn incomplete_forms_are_refused() {
    let (_mock, env, _) = seeded();
    for (args, code, says) in [
        (&[":a.txt"][..], 1, "`leep cat @:a.txt`"),
        (&["main:"], 1, "`leep files main` lists them"),
        (&["main:a.txt", "a.txt"], 4, "REV:PATH is one argument"),
        (&["main~1:a.txt", "a.txt"], 1, "REV:PATH is one argument"),
        (&["main"], 2, "leep cat needs a path"),
    ] {
        let mut all = vec!["cat"];
        all.extend(args);
        let out = env.run(&all);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {}", text(&out));
        assert!(text(&out).contains(says), "{args:?}: {}", text(&out));
    }
}

/// `show --stat` prints the header, then `diff REV --stat`'s lines; with
/// `--json`, a `stat` field equal to `diff --json --stat`'s answer.
#[test]
fn show_stat_prints_the_diff_stat_after_the_header() {
    let (_mock, env, id) = seeded_with(false);
    // `diff REV` reads a working copy's settings.
    stdout(&env.run(&["init"]));
    let shown = stdout(&env.run(&["show", "--stat", "main"]));
    let stat = stdout(&env.run(&["diff", "main", "--stat"]));
    let header = stdout(&env.run(&["show", "main"]));
    assert!(!stat.is_empty());
    assert_eq!(shown, format!("{header}\n{stat}"), "{shown}");
    assert!(
        stat.contains("a.txt") && stat.contains("4 files changed, 4 insertions(+)"),
        "{stat}"
    );

    let v = env.json(&["show", "--stat", "main"]);
    assert_eq!(v["id"], id, "{v}");
    assert_eq!(v["stat"], env.json(&["diff", "main", "--stat"]), "{v}");
    assert_eq!(v["stat"]["insertions"], 4, "{v}");

    let out = env.run(&["show", "--stat", "-p", "main"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
}

/// A root changeset's stat is against nothing: every file added.
#[test]
fn show_stat_of_a_root_changeset() {
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "one\ntwo\n", REG)], &[]);
    let env = Env::new(&mock);
    stdout(&env.run(&["init"]));
    let id = root.to_string();
    let shown = stdout(&env.run(&["show", "--stat", &id]));
    let stat = stdout(&env.run(&["diff", &id, "--stat"]));
    let header = stdout(&env.run(&["show", &id]));
    assert_eq!(shown, format!("{header}\n{stat}"), "{shown}");
    assert!(stat.contains("1 file changed, 2 insertions(+)"), "{stat}");
    let v = env.json(&["show", "--stat", &id]);
    assert_eq!(v["stat"], env.json(&["diff", &id, "--stat"]), "{v}");
}

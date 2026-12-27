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
    let mock = Mock::start();
    let base = mock.seed(None, &[("a.txt", "one\ntwo\n", REG)], &[]);
    let id = mock.seed(
        Some(base),
        &[
            ("a.txt", "one\ntwo\nthree\n", REG),
            ("dir/a:b.txt", "colon\n", REG),
        ],
        &[],
    );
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
    let (_mock, env, id) = seeded();
    // `diff REV` reads a working copy's settings.
    stdout(&env.run(&["init"]));
    let shown = stdout(&env.run(&["show", "--stat", "main"]));
    let stat = stdout(&env.run(&["diff", "main", "--stat"]));
    let header = stdout(&env.run(&["show", "main"]));
    assert!(!stat.is_empty());
    assert_eq!(shown, format!("{header}\n{stat}"), "{shown}");
    assert!(
        stat.contains("a.txt") && stat.contains("2 files changed"),
        "{stat}"
    );

    let v = env.json(&["show", "--stat", "main"]);
    assert_eq!(v["id"], id, "{v}");
    assert_eq!(v["stat"], env.json(&["diff", "main", "--stat"]), "{v}");
    assert_eq!(v["stat"]["insertions"], 2, "{v}");

    let out = env.run(&["show", "--stat", "-p", "main"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
}

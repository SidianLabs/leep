//! Reading changes and reviews: `diff REV`, `show -p`, the quiet default
//! `log`, review verdicts that say where they leave a changeset, conflict
//! markers that explain themselves, and the provenance a land's conflict
//! resolution records. Run against the in-memory mock server.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::{ChangesetId, FileKind};

struct Leep {
    cache: tempfile::TempDir,
}

impl Leep {
    fn new() -> Leep {
        Leep {
            cache: tempfile::tempdir().unwrap(),
        }
    }

    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(dir)
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args);
        c
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(dir, args).output().unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn init(leep: &Leep, mock: &Mock) -> tempfile::TempDir {
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    wc
}

fn head(mock: &Mock) -> ChangesetId {
    mock.data.lock().unwrap().refs["main"]
}

#[test]
fn diff_of_one_revision_is_its_own_change() {
    let leep = Leep::new();
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let second = mock.seed(Some(root), &[("a.txt", "two\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);

    let one = leep.ok(wc.path(), &["diff", &second.to_string()[..12]]);
    let two = leep.ok(wc.path(), &["diff", &root.to_string(), &second.to_string()]);
    assert_eq!(one, two);
    assert!(one.contains("-one\n+two\n"), "{one}");
    // `main` resolves like any revision, and a root diffs against nothing.
    assert_eq!(leep.ok(wc.path(), &["diff", "main"]), one);
    // A name may have been meant as "against main"; an id or `@` is not.
    let hint = |args: &[&str]| text(&leep.run(wc.path(), args).stderr).contains("`leep diff");
    let id = second.to_string();
    assert!(hint(&["diff", "main"]) && hint(&["diff", "main~0", "--stat"]));
    for quiet in [
        &["diff", &id[..12]][..],
        &["diff", "@"],
        &["diff", "main", "@"],
        &["--json", "diff", "main"],
    ] {
        assert!(!hint(quiet), "{quiet:?}");
    }
    let first = leep.ok(wc.path(), &["diff", &root.to_string()]);
    assert!(
        first.contains("--- /dev/null") && first.contains("+one"),
        "{first}"
    );
    let out = leep.run(wc.path(), &["diff", "nope"]);
    assert_eq!(out.status.code(), Some(4), "{}", text(&out.stderr));
}

#[test]
fn diff_takes_paths_where_no_revision_has_the_name() {
    let leep = Leep::new();
    let mock = Mock::start();
    let files = |a: &'static str| {
        [
            ("src/a.txt", a, FileKind::Regular),
            ("docs/b.txt", "b\n", FileKind::Regular),
        ]
    };
    let root = mock.seed(None, &files("one\n"), &[]);
    mock.seed(Some(root), &files("two\n"), &[]);
    let wc = init(&leep, &mock);
    let w = wc.path();
    std::fs::write(w.join("src/a.txt"), "mine\n").unwrap();
    std::fs::remove_file(w.join("docs/b.txt")).unwrap();

    let src = leep.ok(w, &["diff", "--", "src"]);
    assert!(
        src.contains("-two\n+mine\n") && !src.contains("b.txt"),
        "{src}"
    );
    for args in [
        &["diff", "src"][..],
        &["diff", "src/"],
        &["diff", "./src"],
        &["diff", "src/a.txt"],
    ] {
        assert_eq!(leep.ok(w, args), src, "{args:?}");
    }
    assert_eq!(leep.ok(&w.join("src"), &["diff", "a.txt"]), src);
    assert_eq!(leep.ok(&w.join("src"), &["diff", "."]), src);
    // A deleted file is still a path, and several work at once.
    assert!(leep.ok(w, &["diff", "docs/b.txt"]).contains("-b\n"));
    let all = leep.ok(w, &["diff"]);
    assert_eq!(leep.ok(w, &["diff", "src", "docs/b.txt"]), all);
    assert_eq!(leep.ok(w, &["diff", "src", "docs", "src/a.txt"]), all);
    // After a revision, a path limits that revision's own change.
    assert_eq!(
        leep.ok(w, &["diff", "main", "src"]),
        leep.ok(w, &["diff", "main", "--", "src"])
    );

    // Neither a revision nor a path, and a revision after a path.
    for args in [&["diff", "nope"][..], &["diff", "src", "main"]] {
        let out = leep.run(w, args);
        assert_eq!(out.status.code(), Some(4), "{args:?}");
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn diff_says_so_when_a_name_is_ambiguous_or_a_path_is_missing() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("main/a.txt", "one\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);
    let w = wc.path();
    std::fs::write(w.join("main/a.txt"), "mine\n").unwrap();

    let out = leep.run(w, &["diff", "main"]);
    assert!(text(&out.stdout).contains("+one"), "the revision wins");
    assert!(text(&out.stderr).contains("`leep diff -- main`"));
    assert!(leep.ok(w, &["diff", "./main"]).contains("+mine"));

    // Relative to the current directory, so this names main/main.
    let out = leep.run(&w.join("main"), &["diff", "--", "main"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    let err = text(&out.stderr);
    assert!(err.contains("has no main/main"), "{err}");
}

#[test]
fn show_puts_the_parent_in_the_header_and_p_adds_the_patch() {
    let leep = Leep::new();
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let second = mock.seed(Some(root), &[("a.txt", "two\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);

    let shown = leep.ok(wc.path(), &["show", "main"]);
    assert!(
        shown.starts_with(&format!("changeset {second}\nParent: {root}\nAuthor: ")),
        "{shown}"
    );
    assert!(
        shown.contains("M a.txt") && !shown.contains("+two"),
        "{shown}"
    );
    let patched = leep.ok(wc.path(), &["show", "-p", "main"]);
    assert!(patched.starts_with(&shown), "{patched}");
    assert!(patched.contains("-one\n+two\n"), "{patched}");

    let json: serde_json::Value =
        serde_json::from_str(&leep.ok(wc.path(), &["--json", "show", "-p", "main"])).unwrap();
    assert_eq!(json["id"], second.to_string());
    assert!(json["patch"].as_str().unwrap().contains("+two"), "{json}");
    let plain: serde_json::Value =
        serde_json::from_str(&leep.ok(wc.path(), &["--json", "show", "main"])).unwrap();
    assert!(plain.get("patch").is_none());
}

/// Names, messages and metadata are other people's text: `log`, `show` and
/// `status` print their control characters escaped, a value's later lines
/// indented, and a message's tabs as they are. `--json` has the text as it is.
#[cfg(unix)]
#[test]
fn log_show_and_status_print_control_characters_escaped() {
    let leep = Leep::new();
    let mock = Mock::start();
    let odd = "a\u{1b}[2J\nM b\u{9b}\u{202e}.txt";
    let odd_shown = "a\\u{1b}[2J\\nM b\\u{9b}\\u{202e}.txt";
    let message = "sub\u{1b}[31mject\ttab é\r\n\nbo\rdy\u{7}\n";
    let author = "Eve\u{1b}]0;x\u{7} <e@x>\nDate:   never";
    let root = mock.seed(None, &[(odd, "one\n", FileKind::Regular)], &[]);
    {
        let mut d = mock.data.lock().unwrap();
        let mut cs = d.changesets[&root].clone();
        cs.message = message.into();
        cs.author = author.into();
        cs.extra
            .insert("agent.tests".into(), "ok\nAuthor: x\u{8}\n".into());
        let id = d.insert(cs);
        d.set_ref("main", Some(id), "cas", None);
    }
    let wc = init(&leep, &mock);
    let raw = |s: &str| {
        s.chars()
            .any(|c| c != '\n' && c != '\t' && (c.is_control() || c == '\u{202e}'))
    };

    let shown = leep.ok(wc.path(), &["show", "main"]);
    let verbose = leep.ok(wc.path(), &["log", "-v"]);
    for out in [&shown, &verbose] {
        assert!(!raw(out), "{out:?}");
        for want in [
            "Author: Eve\\u{1b}]0;x\\u{7} <e@x>\\nDate:   never\n",
            "agent.tests: ok\n  Author: x\\u{8}\n",
            "    sub\\u{1b}[31mject\ttab é\n    \n    bo\\rdy\\u{7}\n",
        ] {
            assert!(out.contains(want), "{want:?} not in {out:?}");
        }
    }
    assert!(shown.contains(&format!("\nA {odd_shown}\n")), "{shown:?}");
    for args in [&["log"][..], &["log", "--graph"]] {
        let out = leep.ok(wc.path(), args);
        assert!(!raw(&out) && out.contains("sub\\u{1b}[31mject"), "{out:?}");
    }
    for args in [&["log", "--oneline"][..], &["log", "--oneline", "--graph"]] {
        let out = leep.ok(wc.path(), args);
        assert!(!raw(&out), "{out:?}");
        assert!(out.ends_with(" sub\\u{1b}[31mject\ttab é\n"), "{out:?}");
        assert_eq!(out.lines().count(), 1, "{out:?}");
    }

    std::fs::write(wc.path().join(odd), "two\n").unwrap();
    let status = leep.ok(wc.path(), &["status"]);
    assert!(!raw(&status), "{status:?}");
    assert!(status.contains(&format!("\nM {odd_shown}\n")), "{status:?}");

    let json = |args: &[&str]| -> serde_json::Value {
        serde_json::from_str(&leep.ok(wc.path(), args)).unwrap()
    };
    assert_eq!(json(&["--json", "status"])["changes"][0]["path"], odd);
    let entry = &json(&["--json", "log"])["entries"][0];
    assert_eq!(entry["changeset"]["message"], message);
    assert_eq!(entry["changeset"]["author"], author);
    let show = &json(&["--json", "show", "main"])["changeset"];
    assert_eq!(show["message"], message);
}

#[test]
fn log_hides_git_headers_and_message_bodies_unless_verbose() {
    let leep = Leep::new();
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let signature = "-----BEGIN PGP SIGNATURE-----\n".to_string() + &"x".repeat(4000);
    let imported = {
        let mut d = mock.data.lock().unwrap();
        let mut cs = d.changesets[&root].clone();
        cs.parents = vec![root];
        cs.changes.clear();
        cs.message = "subject line\n\nA long body\nthat goes on.\n".into();
        cs.extra
            .insert("git.extra_headers".into(), signature.clone());
        cs.extra.insert("agent.model".into(), "m".into());
        let id = d.insert(cs);
        d.set_ref("main", Some(id), "cas", None);
        id
    };
    let wc = init(&leep, &mock);

    let quiet = leep.ok(wc.path(), &["log", "-n", "1"]);
    assert!(quiet.contains("agent.model: m\n"), "{quiet}");
    assert!(
        !quiet.contains("git.extra_headers") && !quiet.contains("PGP"),
        "{quiet}"
    );
    assert!(quiet.contains("    subject line\n    [...]\n"), "{quiet}");
    assert!(!quiet.contains("A long body"), "{quiet}");

    let full = leep.ok(wc.path(), &["log", "-n", "1", "-v"]);
    assert!(full.contains("git.extra_headers: -----BEGIN PGP"), "{full}");
    assert!(
        full.contains("    A long body\n") && !full.contains("[...]"),
        "{full}"
    );
    assert!(full.len() > quiet.len() + 4000);

    // `--json` is the server's response either way, with `subject` added.
    let json: serde_json::Value =
        serde_json::from_str(&leep.ok(wc.path(), &["--json", "log", "-n", "1"])).unwrap();
    assert_eq!(json["entries"][0]["id"], imported.to_string());
    assert_eq!(
        json["entries"][0]["changeset"]["extra"]["git.extra_headers"],
        signature
    );
    // Plus `subject`, the message's first line, added by the CLI.
    assert_eq!(json["entries"][0]["subject"], "subject line");
    // `show` prints everything.
    assert!(leep
        .ok(wc.path(), &["show", "main"])
        .contains("git.extra_headers"));
}

#[test]
fn a_verdict_says_where_it_leaves_the_changeset() {
    let leep = Leep::new();
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);
    let id = root.to_string();

    let out = leep.run(wc.path(), &["review", "status", &id]);
    assert_eq!(out.status.code(), Some(1));
    let status = text(&out.stdout);
    assert!(
        status.contains("PENDING  a.txt  needs an approval from any reviewer"),
        "{status}"
    );
    assert!(
        status.ends_with(&format!("diff: leep diff {}\n", &id[..12])),
        "{status}"
    );

    let rejected = leep.ok(wc.path(), &["review", "reject", &id, "-m", "no"]);
    assert!(rejected.starts_with("Rejected "), "{rejected}");
    assert!(
        rejected.contains("not yet approved for main:\n  REJECTED a.txt  rejected by mock"),
        "{rejected}"
    );
    let status = leep.run(wc.path(), &["review", "status", &id]);
    assert!(
        text(&status.stdout).contains("\n  rejected by mock: \"no\"\n"),
        "{}",
        text(&status.stdout)
    );
    let approved = leep.ok(wc.path(), &["review", "approve", &id]);
    assert!(
        approved.ends_with("as mock\nnow approved for main\n"),
        "{approved}"
    );
    let status = leep.ok(wc.path(), &["review", "status", &id]);
    assert!(
        status.contains("ok       a.txt  approved by mock (any reviewer)"),
        "{status}"
    );
    // `--json` stays the server's answer.
    let json: serde_json::Value =
        serde_json::from_str(&leep.ok(wc.path(), &["--json", "review", "approve", &id])).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"reviewer": "mock", "verdict": "approve"})
    );
}

/// A verdict on a changeset main already holds still counts for copies,
/// and says so; its status says where it landed instead of "not approved".
#[test]
fn a_verdict_on_a_landed_changeset_says_it_landed() {
    let leep = Leep::new();
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let original = mock.seed(None, &[("a.txt", "zero\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);
    let id = root.to_string();
    {
        let mut d = mock.data.lock().unwrap();
        d.report_on_refs = true;
        d.taken_back = vec![original];
        d.refs.insert("main".into(), root);
    }
    // Landed: nothing left to wait for, so exit 0 and `--wait` returns at once.
    let status = leep.ok(wc.path(), &["review", "status", &id]);
    assert!(
        status.starts_with(&format!(
            "changeset {} on main: landed on main\n",
            &id[..12]
        )),
        "{status}"
    );
    leep.ok(wc.path(), &["review", "status", &id, "--wait=5"]);

    let out = leep.ok(wc.path(), &["review", "reject", &id, "-m", "oops"]);
    assert_eq!(
        out,
        format!(
            "Rejected {} as mock\n\
             already on main: verdicts now only affect copies (cherry-picks, rebases)\n\
             also rejected on {} (your approval of it carried here)\n",
            &id[..12],
            &original.to_string()[..12]
        )
    );
    let out = leep.ok(wc.path(), &["review", "withdraw", &id]);
    assert!(out.contains("also withdrawn on"), "{out}");
}

/// `review status --wait` asks until a verdict comes: approved is exit 0,
/// a rejection stops it at once (exit 1), and running out of time is exit 7,
/// nothing yet.
#[test]
fn review_status_waits_for_the_verdict() {
    use leep_core::review::Verdict;
    let leep = Leep::new();
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);
    let id = root.to_string();

    // Out of time: exit 7, after printing where it stands. `--wait SECS`
    // takes its value with a space too, before or after the revision.
    let out = leep.run(wc.path(), &["review", "status", &id, "--wait", "1"]);
    assert_eq!(out.status.code(), Some(7));
    let out2 = leep.run(wc.path(), &["review", "status", "--wait", "1", &id]);
    assert_eq!(out2.status.code(), Some(7));
    assert!(
        text(&out.stdout).contains("not approved"),
        "{}",
        text(&out.stdout)
    );
    let err = text(&out.stderr);
    assert!(
        err.contains("waiting for approval of") && err.contains("timed out after"),
        "{err}"
    );

    // An approval arriving while it waits ends it with exit 0.
    let data = mock.data.clone();
    let approver = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        data.lock().unwrap().reviews.push((root, Verdict::Approve));
    });
    let out = leep.run(wc.path(), &["review", "status", &id, "--wait=60"]);
    approver.join().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains(": approved"),
        "{}",
        text(&out.stdout)
    );

    // A rejection is an answer too: no point waiting for the clock.
    leep.ok(wc.path(), &["review", "reject", &id, "-m", "no"]);
    let started = std::time::Instant::now();
    let out = leep.run(wc.path(), &["review", "status", &id, "--wait"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
    assert!(
        text(&out.stderr).contains("stopped waiting"),
        "{}",
        text(&out.stderr)
    );
}

/// Two working copies change the same line from `base`; the second land
/// conflicts. Returns the losing working copy.
fn conflict(leep: &Leep, mock: &Mock, base: &str) -> tempfile::TempDir {
    conflict_after(leep, mock, base, false)
}

/// [`conflict`]; with `stack`, the loser commits another file first.
fn conflict_after(leep: &Leep, mock: &Mock, base: &str, stack: bool) -> tempfile::TempDir {
    mock.seed(None, &[("a.txt", base, FileKind::Regular)], &[]);
    let (a, b) = (init(leep, mock), init(leep, mock));
    if stack {
        std::fs::write(b.path().join("b.txt"), "more\n").unwrap();
        leep.ok(b.path(), &["commit", "-m", "b1"]);
    }
    std::fs::write(a.path().join("a.txt"), "from a\n").unwrap();
    std::fs::write(b.path().join("a.txt"), "from b\n").unwrap();
    leep.ok(a.path(), &["commit", "-m", "a"]);
    leep.ok(b.path(), &["commit", "-m", "b"]);
    leep.ok(a.path(), &["land"]);
    b
}

#[test]
fn conflict_markers_drop_an_empty_base_and_explain_the_sections() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.data.lock().unwrap().diff3 = true;
    let b = conflict(&leep, &mock, "base\n");
    let out = leep.run(b.path(), &["land"]);
    assert_eq!(out.status.code(), Some(5));
    let report = text(&out.stdout);
    assert!(
        report.contains("from `<<<<<<< main (landed)` to `=======` is main (landed)"),
        "{report}"
    );
    assert!(report.contains("`||||||| base` section"), "{report}");
    assert_eq!(
        std::fs::read_to_string(b.path().join("a.txt")).unwrap(),
        "<<<<<<< main (landed)\nfrom a\n||||||| base\nbase\n=======\nfrom b\n>>>>>>> yours\n"
    );

    // Deleting only the first marker line still counts as unresolved.
    std::fs::write(
        b.path().join("a.txt"),
        "from a\n||||||| base\nbase\n=======\nfrom b\n",
    )
    .unwrap();
    assert!(leep.ok(b.path(), &["status"]).contains("C a.txt"));
    assert_eq!(
        leep.run(b.path(), &["commit", "-m", "x"]).status.code(),
        Some(5)
    );
    std::fs::write(b.path().join("a.txt"), "from b\n>>>>>>> yours\n").unwrap();
    assert_eq!(
        leep.run(b.path(), &["commit", "-m", "x"]).status.code(),
        Some(5)
    );
    // A heading underline is not a marker.
    std::fs::write(b.path().join("a.txt"), "Title\n=======\nfrom b\n").unwrap();
    leep.ok(b.path(), &["commit", "-m", "x"]);

    // Both sides added to an empty file: no base section at all.
    let mock = Mock::start();
    mock.data.lock().unwrap().diff3 = true;
    let b = conflict(&leep, &mock, "");
    let out = leep.run(b.path(), &["land"]);
    assert_eq!(out.status.code(), Some(5));
    assert_eq!(
        std::fs::read_to_string(b.path().join("a.txt")).unwrap(),
        "<<<<<<< main (landed)\nfrom a\n=======\nfrom b\n>>>>>>> yours\n"
    );
    // Only insertions on both sides: the report says keeping both is the
    // union that carries the review (ADR 0089).
    assert!(
        text(&out.stdout).contains(
            "  C a.txt (markers written; both sides added lines here; keeping both \
             (one side's lines first) carries the review)"
        ),
        "{}",
        text(&out.stdout)
    );
    assert!(
        text(&out.stdout).contains("\nReviews of "),
        "{}",
        text(&out.stdout)
    );

    // A target that requires no review: nothing about reviews.
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.diff3 = true;
        d.review_required = Some(false);
    }
    let b = conflict(&leep, &mock, "");
    let out = leep.run(b.path(), &["land"]);
    assert_eq!(out.status.code(), Some(5));
    let report = text(&out.stdout);
    assert!(
        report.contains("keeping both (one side's lines first) is the usual answer)"),
        "{report}"
    );
    assert!(!report.to_lowercase().contains("review"), "{report}");

    // A slow server: asked once, briefly, and no answer is taken as
    // reviews required.
    let mock = Mock::start();
    let b = conflict(&leep, &mock, "");
    {
        let mut d = mock.data.lock().unwrap();
        d.diff3 = true;
        d.review_required = Some(false);
        d.review_status_delay = Some(std::time::Duration::from_secs(20));
        d.requests.clear();
    }
    let start = std::time::Instant::now();
    let out = leep.run(b.path(), &["land"]);
    assert_eq!(out.status.code(), Some(5));
    assert!(start.elapsed() < std::time::Duration::from_secs(15));
    assert!(
        text(&out.stdout).contains("\nReviews of "),
        "{}",
        text(&out.stdout)
    );
    let asked = mock
        .data
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|r| r.contains("/review-status"))
        .count();
    assert_eq!(asked, 1);
}

/// `leep commit` warns about a file holding a whole conflict, as a
/// resolution that kept its markers would, and commits anyway;
/// `--allow-markers` silences it. A setext heading is no conflict.
#[test]
fn commit_warns_about_leftover_conflict_markers() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);
    std::fs::write(wc.path().join("README.md"), "Title\n=======\n\ntext\n").unwrap();
    std::fs::write(
        wc.path().join("c.txt"),
        "keep\n<<<<<<< yours\nx\n=======\ny\n>>>>>>> main (landed)\n",
    )
    .unwrap();
    let out = leep.run(wc.path(), &["commit", "-m", "x"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains(
            "warning: c.txt:2: a `<<<<<<<`, `=======`, `>>>>>>>` conflict looks unresolved"
        ),
        "{err}"
    );
    assert!(err.contains("--allow-markers"), "{err}");
    assert!(!err.contains("README.md"), "{err}");

    std::fs::write(wc.path().join("c.txt"), "<<<<<<< a\n=======\n>>>>>>> b\n").unwrap();
    let out = leep.run(wc.path(), &["commit", "-m", "y", "--allow-markers"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        !text(&out.stderr).contains("warning"),
        "{}",
        text(&out.stderr)
    );
}

/// `leep commit` and `leep amend` warn, and go on, when they record a file
/// named like a secret; the documented examples (`.env.example`) are not
/// warned about, and `--allow-secrets` silences it.
#[test]
fn commit_warns_about_files_named_like_secrets() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);
    std::fs::write(wc.path().join(".env"), "API_KEY=x\n").unwrap();
    std::fs::write(wc.path().join(".env.example"), "API_KEY=\n").unwrap();
    std::fs::create_dir(wc.path().join("certs")).unwrap();
    std::fs::write(wc.path().join("certs/server.pem"), "pem\n").unwrap();
    let out = leep.run(wc.path(), &["commit", "-m", "x"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("warning: committing 2 files named like secrets: .env, certs/server.pem"),
        "{err}"
    );
    assert!(err.contains(".leepignore"), "{err}");
    assert!(err.contains("--allow-secrets"), "{err}");
    assert!(!err.contains(".env.example"), "{err}");

    std::fs::write(wc.path().join(".env"), "API_KEY=y\n").unwrap();
    let out = leep.run(wc.path(), &["commit", "-m", "y", "--allow-secrets"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        !text(&out.stderr).contains("warning"),
        "{}",
        text(&out.stderr)
    );
    // An edit to a file that is not secret-shaped says nothing.
    std::fs::write(wc.path().join("a.txt"), "two\n").unwrap();
    let out = leep.run(wc.path(), &["commit", "-m", "z"]);
    assert!(
        !text(&out.stderr).contains("secret"),
        "{}",
        text(&out.stderr)
    );
    // `leep amend` warns about what it folds in, whatever the case of the
    // name; `--allow-secrets` silences it there too.
    std::fs::write(wc.path().join("PROD.KEY"), "k\n").unwrap();
    let out = leep.run(wc.path(), &["amend"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("warning: committing 1 file named like a secret: PROD.KEY"),
        "{}",
        text(&out.stderr)
    );
    std::fs::write(wc.path().join("PROD.KEY"), "k2\n").unwrap();
    let out = leep.run(wc.path(), &["amend", "--allow-secrets"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        !text(&out.stderr).contains("warning"),
        "{}",
        text(&out.stderr)
    );
}

/// `--trailer` and `commit.trailers` in `.leep/config.json` append trailers
/// to the message, config first.
#[test]
fn commit_appends_trailers_from_config_and_flags() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);
    let cfg = wc.path().join(".leep/config.json");
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
    v["commit"] = serde_json::json!({
        "trailers": ["Co-Authored-By: Claude <noreply@anthropic.com>"]
    });
    std::fs::write(&cfg, serde_json::to_vec(&v).unwrap()).unwrap();
    std::fs::write(wc.path().join("a.txt"), "two\n").unwrap();
    leep.ok(
        wc.path(),
        &[
            "commit",
            "-m",
            "cli: change a\n\nWhy.",
            "--trailer",
            "Refs=#12",
        ],
    );
    let tip = head_of(&leep, wc.path());
    assert_eq!(
        mock.data.lock().unwrap().changesets[&tip].message,
        "cli: change a\n\nWhy.\n\nCo-Authored-By: Claude <noreply@anthropic.com>\nRefs: #12"
    );
    std::fs::write(wc.path().join("a.txt"), "three\n").unwrap();
    let out = leep.run(wc.path(), &["commit", "-m", "x", "--trailer", "bad key=v"]);
    assert_eq!(out.status.code(), Some(1));
}

fn head_of(leep: &Leep, wc: &Path) -> ChangesetId {
    text(&leep.run(wc, &["--json", "status"]).stdout)
        .parse::<serde_json::Value>()
        .unwrap()["base"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn the_resolution_of_a_land_names_what_it_replaces() {
    let leep = Leep::new();
    let mock = Mock::start();
    // A stack of two: both are what the land tried to add.
    let b = conflict_after(&leep, &mock, "base\n", true);
    let tip: ChangesetId = text(&leep.run(b.path(), &["--json", "status"]).stdout)
        .parse::<serde_json::Value>()
        .unwrap()["base"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let first = mock.data.lock().unwrap().changesets[&tip].parents[0];

    let out = leep.run(b.path(), &["land"]);
    assert_eq!(out.status.code(), Some(5));
    assert!(
        text(&out.stdout).contains("replaces 2 changesets"),
        "{}",
        text(&out.stdout)
    );
    // Two messages, so none to reuse.
    assert!(
        text(&out.stdout).contains("then run `leep commit -m MESSAGE`"),
        "{}",
        text(&out.stdout)
    );
    let onto = head(&mock);
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(b.path().join(".leep/state.json")).unwrap()).unwrap();
    assert_eq!(
        state["resolving"],
        serde_json::json!({
            "from": [tip.to_string(), first.to_string()],
            "target_ref": "main",
            "onto": onto.to_string(),
        })
    );
    let status: serde_json::Value =
        serde_json::from_str(&leep.ok(b.path(), &["--json", "status"])).unwrap();
    assert_eq!(status["resolving"], state["resolving"]);
    assert!(leep
        .ok(b.path(), &["status"])
        .contains("resolving the land of"));

    std::fs::write(b.path().join("a.txt"), "both\n").unwrap();
    leep.ok(b.path(), &["resolve", "a.txt"]);
    let id: ChangesetId = leep
        .ok(b.path(), &["commit", "-m", "b, resolved"])
        .trim()
        .parse()
        .unwrap();
    let cs = mock.data.lock().unwrap().changesets[&id].clone();
    assert_eq!(cs.parents, [onto]);
    assert_eq!(cs.extra[EXTRA_REBASED_FROM], format!("{tip},{first}"));

    // A second commit on top is not a resolution.
    std::fs::write(b.path().join("c.txt"), "c\n").unwrap();
    let next: ChangesetId = leep
        .ok(b.path(), &["commit", "-m", "after"])
        .trim()
        .parse()
        .unwrap();
    assert!(!mock.data.lock().unwrap().changesets[&next]
        .extra
        .contains_key(EXTRA_REBASED_FROM));

    assert!(leep.ok(b.path(), &["land"]).contains("Landed"));
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(b.path().join(".leep/state.json")).unwrap()).unwrap();
    assert!(state.get("resolving").is_none(), "{state}");
}

/// One changeset replaced: its resolution commit reuses its message.
#[test]
fn the_resolution_of_one_changeset_defaults_to_its_message() {
    let leep = Leep::new();
    let mock = Mock::start();
    let b = conflict(&leep, &mock, "base\n");
    let out = leep.run(b.path(), &["land"]);
    assert_eq!(out.status.code(), Some(5));
    assert!(
        text(&out.stdout).contains("then run `leep commit` (its message by default)"),
        "{}",
        text(&out.stdout)
    );
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(b.path().join(".leep/state.json")).unwrap()).unwrap();
    assert_eq!(state["resolving"]["message"], "b");

    std::fs::write(b.path().join("a.txt"), "both\n").unwrap();
    leep.ok(b.path(), &["resolve", "a.txt"]);
    let id: ChangesetId = leep.ok(b.path(), &["commit"]).trim().parse().unwrap();
    let cs = mock.data.lock().unwrap().changesets[&id].clone();
    assert_eq!(cs.message, "b");
    assert!(cs.extra.contains_key(EXTRA_REBASED_FROM));
    // Past the resolution, a commit needs its own message again.
    std::fs::write(b.path().join("c.txt"), "c\n").unwrap();
    let out = leep.run(b.path(), &["commit"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("message is required"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn a_checkout_forgets_the_conflicted_land() {
    let leep = Leep::new();
    let mock = Mock::start();
    let b = conflict(&leep, &mock, "base\n");
    assert_eq!(leep.run(b.path(), &["land"]).status.code(), Some(5));
    leep.ok(b.path(), &["reset", "--hard", "--force", "main"]);
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(b.path().join(".leep/state.json")).unwrap()).unwrap();
    assert!(state.get("resolving").is_none(), "{state}");
}

/// A land that needs review is a step of the workflow: the person reads
/// which paths wait for whom and which `OWNERS` file named them, without the
/// HTTP status or a request id; `--json` keeps both.
#[test]
fn a_land_refused_for_review_reads_as_guidance() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    {
        let mut d = mock.data.lock().unwrap();
        d.require_review.insert("main".into());
        d.codes = true;
        d.review_owners = (
            vec!["rhea".into()],
            vec!["src/OWNERS".into(), "OWNERS".into()],
        );
    }
    let wc = init(&leep, &mock);
    std::fs::write(wc.path().join("a.txt"), "two\n").unwrap();
    leep.ok(wc.path(), &["commit", "-m", "change"]);
    let out = leep.run(wc.path(), &["land"]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(
        err.contains("needs review before it can land on main:\n  PENDING  a.txt  needs one of: rhea (from src/OWNERS, OWNERS)\n"),
        "{err}"
    );
    assert!(
        err.contains("hint: ask one to run `leep review approve "),
        "{err}"
    );
    // The status as the client prints it ("(422 ..." or "returned 422 ..."),
    // not a bare "422", which a changeset id can contain.
    assert!(
        !err.contains("(422") && !err.contains("returned 422") && !err.contains("Unprocessable"),
        "{err}"
    );
    assert!(!err.contains("request id"), "{err}");

    let out = leep.run(wc.path(), &["--json", "land"]);
    assert_eq!(out.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let e = &v["error"];
    assert_eq!(e["server_code"], "needs_review");
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("(422 Unprocessable Entity)"),
        "{e}"
    );
    assert!(e["request_id"].is_string(), "{e}");
    assert!(
        e["hint"].as_str().unwrap().contains("leep review request"),
        "{e}"
    );
}

/// `review show` puts a change under review on one page: request, message,
/// author, per-path status with its stat, and `--diff` for the diff.
#[test]
fn review_show_puts_request_status_and_stat_together() {
    use leep_core::api::{ReviewRequest, ReviewRequestEntry, ReviewRequestState};
    let leep = Leep::new();
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "one\ntwo\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);
    std::fs::write(wc.path().join("a.txt"), "one\nthree\nfour\n").unwrap();
    leep.ok(wc.path(), &["commit", "-m", "cli: change a\n\nbecause"]);
    let id = head_of(&leep, wc.path());
    {
        let mut d = mock.data.lock().unwrap();
        d.review_owners = (vec!["rhea".into()], vec!["OWNERS".into()]);
        d.review_requests.push(ReviewRequestEntry {
            request: ReviewRequest {
                id: 3,
                changeset: id,
                target_ref: "main".into(),
                requester: "ada".into(),
                reviewers: vec!["rhea".into()],
                message: "please look".into(),
                created: 0,
                state: ReviewRequestState::Open,
                closed: None,
                landed_as: None,
            },
            created_by: None,
            title: None,
            approved_by: vec![],
            rejected_by: vec![],
            paths: vec![],
            changed: 0,
            outcome: None,
            verdicts: Vec::new(),
            closed_reason: None,
            superseded_by: None,
        });
    }
    let _ = root;
    for arg in ["#3", "3", &id.to_string()[..12]] {
        let out = leep.ok(wc.path(), &["review", "show", arg]);
        assert!(
            out.starts_with(&format!("changeset {id}\nAuthor: tester\n")),
            "{out}"
        );
        assert!(
            out.contains("\n    cli: change a\n\n    because\n"),
            "{out}"
        );
        assert!(
            out.contains("#3 open ") && out.contains("    > please look"),
            "{out}"
        );
        assert!(
            out.contains("  PENDING  a.txt  +2 -1       needs one of: rhea (from OWNERS)"),
            "{out}"
        );
        assert!(
            out.contains("1 file changed, 2 insertions(+), 1 deletion(-)"),
            "{out}"
        );
        assert!(!out.contains("+three"), "{out}");
    }
    let out = leep.ok(wc.path(), &["review", "show", "#3", "--diff"]);
    assert!(out.contains("+three\n+four\n"), "{out}");
    let v: serde_json::Value =
        serde_json::from_str(&leep.ok(wc.path(), &["--json", "review", "show", "3"])).unwrap();
    assert_eq!(v["requests"][0]["id"], 3);
    assert_eq!(
        v["stat"][0],
        serde_json::json!({"path": "a.txt", "added": 2, "removed": 1})
    );
    assert_eq!(
        v["status"]["paths"][0]["owners_files"],
        serde_json::json!(["OWNERS"])
    );
    // `#N` that does not exist is not found; plain digits fall back to a revision.
    assert_eq!(
        leep.run(wc.path(), &["review", "show", "#9"]).status.code(),
        Some(4)
    );
}

/// `review show --checkout DIR` writes the change's tree into a fresh
/// working copy of its own and leaves the reviewer's alone: same files,
/// same base, same ref, nothing untracked.
#[test]
fn review_show_checkout_leaves_the_reviewers_working_copy_alone() {
    let leep = Leep::new();
    let mock = Mock::start();
    let root = mock.seed(
        None,
        &[
            ("a.txt", "one\n", FileKind::Regular),
            ("Cargo.toml", "[workspace]\n", FileKind::Regular),
        ],
        &[],
    );
    // The author's change, on a review ref the reviewer never switches to.
    let change = mock.seed_on(
        "review/x",
        Some(root),
        &[
            ("a.txt", "two\n", FileKind::Regular),
            ("src/new.rs", "fn main() {}\n", FileKind::Regular),
        ],
        &[],
    );
    let wc = init(&leep, &mock);
    std::fs::write(wc.path().join("a.txt"), "mine\n").unwrap();
    let status_before = leep.ok(wc.path(), &["status"]);

    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().join("r");
    let d = dir.to_str().unwrap();
    let out = leep.ok(wc.path(), &["review", "show", "review/x", "--checkout", d]);
    assert!(out.contains("Checked out "), "{out}");
    assert!(out.contains("(3 files); your working copy"), "{out}");
    assert!(out.contains("\n  cargo test --workspace\n"), "{out}");
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "two\n");
    assert!(dir.join("src/new.rs").is_file());
    // The scratch copy is a working copy at the change, clean.
    let st = leep.ok(&dir, &["--json", "status"]);
    let v: serde_json::Value = serde_json::from_str(&st).unwrap();
    assert_eq!(v["changes"], serde_json::json!([]), "{st}");
    let log = leep.ok(&dir, &["log", "-n", "1"]);
    assert!(log.contains(&change.to_string()[..12]), "{log}");

    // The reviewer's copy: same edit, same base, ref untouched.
    assert_eq!(
        std::fs::read_to_string(wc.path().join("a.txt")).unwrap(),
        "mine\n"
    );
    assert_eq!(leep.ok(wc.path(), &["status"]), status_before);
    assert_eq!(head(&mock), root);
    assert_eq!(mock.data.lock().unwrap().refs["review/x"], change);

    // Not into a directory with files, nor inside a working copy.
    let again = leep.run(wc.path(), &["review", "show", "review/x", "--checkout", d]);
    assert_eq!(again.status.code(), Some(1));
    assert!(
        text(&again.stderr).contains("is not empty"),
        "{}",
        text(&again.stderr)
    );
    let inside = wc.path().join("scratch");
    let bad = leep.run(
        wc.path(),
        &[
            "review",
            "show",
            "review/x",
            "--checkout",
            inside.to_str().unwrap(),
        ],
    );
    assert_eq!(bad.status.code(), Some(1));
    assert!(
        text(&bad.stderr).contains("inside the working copy"),
        "{}",
        text(&bad.stderr)
    );
    assert!(
        !inside.exists(),
        "a refused checkout leaves no directory behind"
    );

    // `--json` carries where it went.
    let dir2 = scratch.path().join("j");
    let v: serde_json::Value = serde_json::from_str(&leep.ok(
        wc.path(),
        &[
            "--json",
            "review",
            "show",
            "review/x",
            "--checkout",
            dir2.to_str().unwrap(),
        ],
    ))
    .unwrap();
    assert_eq!(v["checkout"]["base"], change.to_string());
    assert_eq!(v["checkout"]["written"], 3);
    assert_eq!(
        v["checkout"]["test"],
        serde_json::json!(["cargo test --workspace"])
    );
}

/// `review approve` and `reject` take a request number as `review show`
/// does, judge against the request's ref (or `--ref`), and a rejection's
/// reason shows in `review status` and `review show`.
#[test]
fn verdicts_take_a_request_number_and_its_ref() {
    use leep_core::api::{ReviewRequest, ReviewRequestEntry, ReviewRequestState};
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);
    std::fs::write(wc.path().join("a.txt"), "two\n").unwrap();
    leep.ok(wc.path(), &["commit", "-m", "cli: change a"]);
    let id = head_of(&leep, wc.path());
    let short = &id.to_string()[..12];
    mock.data
        .lock()
        .unwrap()
        .review_requests
        .push(ReviewRequestEntry {
            request: ReviewRequest {
                id: 7,
                changeset: id,
                target_ref: "release".into(),
                requester: "ada".into(),
                reviewers: vec!["mock".into()],
                message: String::new(),
                created: 0,
                state: ReviewRequestState::Open,
                closed: None,
                landed_as: None,
            },
            created_by: None,
            title: None,
            approved_by: vec![],
            rejected_by: vec![],
            paths: vec![],
            changed: 0,
            outcome: None,
            verdicts: vec![],
            closed_reason: None,
            superseded_by: None,
        });

    let out = leep.ok(wc.path(), &["review", "reject", "7", "-m", "needs a test"]);
    assert!(
        out.starts_with(&format!("Rejected {short} as mock\n")),
        "{out}"
    );
    assert!(out.contains("not yet approved for release:\n"), "{out}");
    let status = leep.run(wc.path(), &["review", "status", short]);
    assert_eq!(status.status.code(), Some(1));
    let status = text(&status.stdout);
    assert!(
        status
            .contains("  REJECTED a.txt  rejected by mock\n  rejected by mock: \"needs a test\"\n"),
        "{status}"
    );
    let show = leep.ok(wc.path(), &["review", "show", "#7"]);
    assert!(
        show.contains("rejected by mock\n  rejected by mock: \"needs a test\"\n"),
        "{show}"
    );

    let out = leep.ok(wc.path(), &["review", "approve", "#7"]);
    assert!(out.ends_with("now approved for release\n"), "{out}");
    let status = leep.ok(wc.path(), &["review", "status", short]);
    assert!(!status.contains("needs a test"), "{status}");
    let out = leep.ok(wc.path(), &["review", "approve", "#7", "--ref", "next"]);
    assert!(out.ends_with("now approved for next\n"), "{out}");
    // A changeset id with a request open for it is judged on the
    // request's ref too, not on the reviewer's own working copy's.
    let out = leep.ok(wc.path(), &["review", "approve", short]);
    assert!(out.ends_with("now approved for release\n"), "{out}");
    // `--ref` alone names the ref whose head is approved.
    mock.data.lock().unwrap().refs.insert("feature".into(), id);
    let out = leep.ok(wc.path(), &["review", "approve", "--ref", "feature"]);
    assert!(
        out.starts_with(&format!("Approved {short} as mock\n"))
            && out.ends_with("now approved for release\n"),
        "{out}"
    );
    // Without a revision or --ref there is nothing to approve.
    assert_eq!(
        leep.run(wc.path(), &["review", "approve"]).status.code(),
        Some(2)
    );
    // With no open request the working copy's ref is the one left.
    mock.data.lock().unwrap().review_requests[0].request.state = ReviewRequestState::Landed;
    let out = leep.ok(wc.path(), &["review", "approve", short]);
    assert!(out.ends_with("now approved for main\n"), "{out}");
    // `#N` that names no request is not found, not a revision.
    assert_eq!(
        leep.run(wc.path(), &["review", "approve", "#9"])
            .status
            .code(),
        Some(4)
    );
}

#[test]
fn commit_and_amend_read_the_message_from_a_file_or_stdin() {
    use std::io::Write;
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);
    let w = wc.path();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("msg");
    let file = file.to_str().unwrap();
    let message = |id: &str| {
        mock.data.lock().unwrap().changesets[&id.trim().parse().unwrap()]
            .message
            .clone()
    };

    std::fs::write(w.join("a.txt"), "two\n").unwrap();
    for (bad, why) in [(None, "cannot read"), (Some("\n \n"), "is empty")] {
        if let Some(body) = bad {
            std::fs::write(file, body).unwrap();
        }
        let out = leep.run(w, &["commit", "-F", file]);
        assert_eq!(out.status.code(), Some(1));
        assert!(text(&out.stderr).contains(why), "{}", text(&out.stderr));
    }
    let text_in = "cli: x\n\n# kept\nwhy\n\n";
    let kept = "cli: x\n\n# kept\nwhy";
    std::fs::write(file, text_in).unwrap();
    let out = leep.run(w, &["commit", "-F", file, "-m", "no"]);
    assert_eq!(out.status.code(), Some(2));
    let id = leep.ok(w, &["commit", "-F", file]);
    assert_eq!(message(&id), kept);

    std::fs::write(file, "better\n").unwrap();
    let id = leep.ok(w, &["amend", "-F", file]);
    assert_eq!(message(&id), "better");

    // A message file among the changes is committed, as any new file is.
    std::fs::write(w.join("msg"), text_in).unwrap();
    let out = leep.run(w, &["commit", "-F", "msg"]);
    assert!(out.status.success());
    assert!(text(&out.stderr).contains("records it too"));

    std::fs::write(w.join("a.txt"), "three\n").unwrap();
    let mut child = leep
        .command(w, &["commit", "-F", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(text_in.as_bytes()).unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(message(&text(&out.stdout)), kept);
}

/// On a target that requires no review, `review show` says so once and
/// lists each path once, with its counts; `--diff` adds only the diff.
#[test]
fn review_show_lists_each_path_once_where_no_review_is_required() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("a.txt", "one\n", FileKind::Regular),
            ("b.txt", "two\n", FileKind::Regular),
        ],
        &[],
    );
    let wc = init(&leep, &mock);
    std::fs::write(wc.path().join("a.txt"), "one\nmore\n").unwrap();
    std::fs::write(wc.path().join("b.txt"), "2\n").unwrap();
    leep.ok(wc.path(), &["commit", "-m", "both"]);
    let id = head_of(&leep, wc.path()).to_string();
    mock.data.lock().unwrap().review_required = Some(false);
    for extra in [None, Some("--diff")] {
        let mut args = vec!["review", "show", &id[..12]];
        args.extend(extra);
        let out = leep.ok(wc.path(), &args);
        let page = out.split("\ndiff --git").next().unwrap();
        for (path, delta) in [("a.txt", "+1 -0"), ("b.txt", "+1 -1")] {
            let lines: Vec<&str> = page
                .lines()
                .filter(|l| l.starts_with("  ") && l.split_whitespace().nth(1) == Some(path))
                .collect();
            assert_eq!(lines.len(), 1, "{extra:?} {path}: {out}");
            assert!(lines[0].contains(delta), "{extra:?}: {out}");
        }
        assert_eq!(page.matches("requires no review").count(), 1, "{out}");
        assert!(page.contains("\ndiff: leep diff "), "{out}");
    }
}

#[test]
fn a_blame_that_stopped_short_says_so_and_succeeds() {
    let mock = Mock::start();
    let id = mock.seed(None, &[("cut.txt", "a\n", FileKind::Regular)], &[]);
    let leep = Leep::new();
    let wc = init(&leep, &mock);
    let out = leep.run(wc.path(), &["--server", &mock.url, "blame", "cut.txt"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("blame is incomplete (too_large)") && err.contains(&id.to_string()[..12]),
        "{err}"
    );
    assert!(
        text(&out.stdout).contains("| hello"),
        "{}",
        text(&out.stdout)
    );
    // `--json` carries the field, and says the same on stderr.
    let out = leep.run(
        wc.path(),
        &["--server", &mock.url, "--json", "blame", "cut.txt"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["cut"]["reason"], "too_large");
    assert_eq!(v["cut"]["at"][0], id.to_string());
}

/// A bare number that is neither a review request nor a revision says the
/// request first, as the inbox numbers them, and stays "not found" (exit 4,
/// `not_found` in `--json`) for `show` and each verdict.
#[test]
fn a_verdict_on_a_number_with_no_request_says_so() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "1\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);
    let cases: [&[&str]; 4] = [
        &["review", "approve", "2"],
        &["review", "reject", "2", "-m", "no"],
        &["review", "withdraw", "2"],
        &["review", "show", "2"],
    ];
    for args in cases {
        let out = leep.run(wc.path(), args);
        assert_eq!(out.status.code(), Some(4), "{args:?}");
        let err = text(&out.stderr);
        assert!(
            err.contains("there is no review request #2, and no changeset or revision 2")
                && err.contains("`leep review inbox` lists the requests waiting for you"),
            "{args:?}: {err}"
        );
        let mut json = vec!["--json"];
        json.extend(args);
        let out = leep.run(wc.path(), &json);
        assert_eq!(out.status.code(), Some(4), "{args:?}");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["error"]["code"], "not_found", "{args:?}: {v}");
    }
}

/// `log --path`, `provenance --path` and `last-change` read a path from the
/// repository's root. Typed from a subdirectory as a path from there, it
/// finds nothing; the answer then names the path it is from the root, as
/// the argument to give instead, so the revision and the rest still apply.
#[test]
fn a_path_typed_from_a_subdirectory_is_named_from_the_root() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("sub/a.txt", "1\n", FileKind::Regular),
            ("-d/b.txt", "1\n", FileKind::Regular),
            ("top.txt", "1\n", FileKind::Regular),
        ],
        &[],
    );
    let wc = init(&leep, &mock);
    let sub = wc.path().join("sub");
    let note = "from this directory, a.txt is sub/a.txt from the root: give it as";
    // Each command as typed, the argument its answer suggests, and that
    // argument given with the same revision.
    let cases: [(&[&str], &str, &[&str]); 3] = [
        (
            &["log", "main", "--path", "a.txt"],
            "`--path=sub/a.txt`",
            &["log", "main", "--path=sub/a.txt"],
        ),
        (
            &["provenance", "main", "--path", "a.txt"],
            "`--path=sub/a.txt`",
            &["provenance", "main", "--path=sub/a.txt"],
        ),
        (
            &["last-change", "--rev", "main", "a.txt"],
            "`sub/a.txt`",
            &["last-change", "--rev", "main", "sub/a.txt"],
        ),
    ];
    for (typed, arg, given) in cases {
        let out = leep.run(&sub, typed);
        let err = text(&out.stderr);
        assert!(err.contains(&format!("{note} {arg}")), "{typed:?}: {err}");
        let out = leep.run(&sub, given);
        assert!(out.status.success(), "{given:?}: {}", text(&out.stderr));
        let said = text(&out.stdout);
        assert!(
            !said.is_empty() && !said.starts_with("no matching"),
            "{given:?}: {said}"
        );
        assert!(
            !text(&out.stderr).contains("from this directory"),
            "{given:?}"
        );
    }
    // A path from the root that starts with `-` goes after `--`.
    let dash = wc.path().join("-d");
    let out = leep.run(&dash, &["last-change", "--rev", "main", "b.txt"]);
    assert_eq!(out.status.code(), Some(4));
    let err = text(&out.stderr);
    assert!(err.contains("give it as `-- -d/b.txt`"), "{err}");
    let out = leep.run(&dash, &["last-change", "--rev", "main", "--", "-d/b.txt"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = leep.run(&dash, &["log", "--path", "b.txt"]);
    assert!(text(&out.stderr).contains("give it as `--path=-d/b.txt`"));
    let out = leep.run(&dash, &["log", "--path=-d/b.txt"]);
    assert!(out.status.success() && !text(&out.stdout).is_empty());
    // Nothing to name: at the root, or a path that is not here either.
    for (cwd, path) in [(wc.path(), "a.txt"), (sub.as_path(), "nowhere.txt")] {
        let out = leep.run(cwd, &["log", "--path", path]);
        assert!(out.status.success());
        assert!(!text(&out.stderr).contains("from this directory"), "{path}");
        let out = leep.run(cwd, &["last-change", path]);
        assert_eq!(out.status.code(), Some(4));
        assert!(!text(&out.stderr).contains("from this directory"), "{path}");
    }
}

/// `blame` and `cat` read a path from the repository's root too. Typed
/// from a subdirectory, a path that finds nothing there but names a file
/// from where the user is gets a hint naming the path to give; the command
/// still fails and reads nothing else.
#[test]
fn blame_and_cat_from_a_subdirectory_name_the_path_from_the_root() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("sub/a.txt", "1\n", FileKind::Regular),
            ("top.txt", "1\n", FileKind::Regular),
        ],
        &[],
    );
    mock.data.lock().unwrap().blame_checks_paths = true;
    let wc = init(&leep, &mock);
    let sub = wc.path().join("sub");
    let leads = [
        (
            "blame",
            "has it on the server, from the repository's root; ",
        ),
        ("cat", "the path is from the repository's root; "),
    ];
    for (cmd, lead) in leads {
        for typed in ["a.txt", "./a.txt"] {
            let out = leep.run(&sub, &[cmd, "main", typed]);
            assert_eq!(out.status.code(), Some(4), "{cmd}: {}", text(&out.stderr));
            let err = text(&out.stderr);
            let note = format!(
                "{lead}from this directory, {typed} is sub/a.txt from the root: \
                 give it as `sub/a.txt`"
            );
            assert!(err.contains(&note), "{cmd} {typed}: {err}");
            assert!(out.stdout.is_empty(), "{cmd} read another file");
        }
        let out = leep.run(&sub, &[cmd, "main", "sub/a.txt"]);
        assert!(out.status.success(), "{cmd}: {}", text(&out.stderr));
        assert!(!text(&out.stderr).contains("from this directory"), "{cmd}");
        // Nothing to name: a path that is not here either, or at the root.
        for (cwd, path) in [(sub.as_path(), "nowhere.txt"), (wc.path(), "a.txt")] {
            let out = leep.run(cwd, &[cmd, "main", path]);
            assert_eq!(out.status.code(), Some(4), "{cmd} {path}");
            assert!(
                !text(&out.stderr).contains("from this directory"),
                "{cmd} {path}: {}",
                text(&out.stderr)
            );
        }
    }
    // `./new.txt` at the root names the path the server reads, so there is
    // nothing to suggest: no note, and blame's usual hint for a file that
    // is not committed.
    std::fs::write(wc.path().join("new.txt"), "draft\n").unwrap();
    for args in [
        &["blame", "main", "./new.txt"][..],
        &["cat", "main", "./new.txt"],
        &["last-change", "--rev", "main", "./new.txt"],
        &["log", "main", "--path", "./new.txt"],
    ] {
        let out = leep.run(wc.path(), args);
        let err = text(&out.stderr);
        assert!(!err.contains("from this directory"), "{args:?}: {err}");
        if args[0] == "blame" {
            assert_eq!(out.status.code(), Some(4), "{err}");
            assert!(err.contains("commit a new file before blaming it"), "{err}");
        }
    }
}

/// `log --path` of a path no changeset changed says so on stderr, which a
/// misspelled path would otherwise not show; not with `--json`.
#[test]
fn log_of_a_path_nothing_changed_says_so() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "1\n", FileKind::Regular)], &[]);
    let wc = init(&leep, &mock);
    for oneline in [false, true] {
        let mut args = vec!["log", "--path", "b.txt"];
        if oneline {
            args.push("--oneline");
        }
        let out = leep.run(wc.path(), &args);
        assert!(out.status.success());
        assert_eq!(text(&out.stdout), "");
        let err = text(&out.stderr);
        assert!(
            err.contains("no changeset in this history changes b.txt; paths are from"),
            "{err}"
        );
    }
    let out = leep.run(wc.path(), &["log", "--path", "b.txt", "--author", "nobody"]);
    assert!(text(&out.stderr).contains("changes b.txt with these filters"));
    let out = leep.run(wc.path(), &["--json", "log", "--path", "b.txt"]);
    assert!(out.status.success());
    assert!(!text(&out.stderr).contains("no changeset"));
    // `-n 0` asks for no entries, so an empty answer says nothing of the path.
    for oneline in [false, true] {
        let mut args = vec!["log", "--path", "b.txt", "-n", "0"];
        if oneline {
            args.push("--oneline");
        }
        let out = leep.run(wc.path(), &args);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(
            !text(&out.stderr).contains("no changeset"),
            "{}",
            text(&out.stderr)
        );
    }
    let out = leep.run(wc.path(), &["log", "--path", "a.txt"]);
    assert!(
        !text(&out.stderr).contains("no changeset"),
        "{}",
        text(&out.stderr)
    );
}

//! `leep log -L` (ADR 0144), by running the `leep` binary against the
//! in-memory mock server's canned pages: the forms, `:NAME:` lookup, the
//! printed blocks, paging, `-n`, `--json`, stops, a cursor that does not
//! move on, and an older server.

mod common;

use std::process::{Command, Output};

use common::Mock;
use leep_core::api::{ChangesetInfo, LineLogEntry, LineLogResponse, LineLogStop, LineRange};
use leep_core::{ChangesetId, FileKind, Hash, RepoPath};
use serde_json::Value;

const REG: FileKind = FileKind::Regular;

const LIB: &str = "\
fn a() {
    1;
}

/// B.
fn b() -> u8 {
    2
}

#[cfg(unix)]
fn twin() {}

#[cfg(not(unix))]
fn twin() {}

impl S {
    fn b(&self) {}
}
";

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

struct Env {
    mock: Mock,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
    head: ChangesetId,
}

impl Env {
    fn new(pages: Option<Vec<LineLogResponse>>) -> Env {
        let mock = Mock::start();
        let head = mock.seed(
            None,
            &[
                ("src/lib.rs", LIB, REG),
                ("README.md", "# Hi\nthere\n", REG),
            ],
            &[],
        );
        mock.data.lock().unwrap().line_log = pages;
        Env {
            mock,
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
            head,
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
            .env("LEEP_SERVER", &self.mock.url)
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    /// The query strings of the line log requests, in order.
    fn asked(&self) -> Vec<String> {
        let d = self.mock.data.lock().unwrap();
        d.queries
            .iter()
            .filter(|(p, _)| p == "log_lines")
            .map(|(_, q)| q.clone())
            .collect()
    }
}

/// A changeset for an entry, made up: the client prints what it is sent.
fn info(n: u8, message: &str) -> ChangesetInfo {
    let mut cs = leep_core::Changeset {
        parents: Vec::new(),
        author: "ada".into(),
        timestamp: 1_700_000_000,
        message: message.into(),
        changes: Default::default(),
        extra: Default::default(),
    };
    cs.timestamp += n as i64;
    ChangesetInfo {
        id: ChangesetId(Hash::of_blob(&[n])),
        changeset: cs,
        generation: n as u64,
        root_tree: Hash::of_blob(b"t"),
        path_at: None,
        renamed: None,
        created_by: None,
    }
}

fn lines(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// A range part with its counts taken from its lines.
fn part(old_start: u32, new_start: u32, old: Vec<String>, new: Vec<String>) -> LineRange {
    LineRange {
        old_start,
        old_lines: old.len() as u32,
        new_start,
        new_lines: new.len() as u32,
        old,
        new,
    }
}

fn entry(n: u8, path: &str, from: Option<&str>, created: bool, r: LineRange) -> LineLogEntry {
    LineLogEntry {
        changeset: info(n, &format!("change {n}\n\nbody")),
        path: RepoPath::new(path).unwrap(),
        from: from.map(|f| RepoPath::new(f).unwrap()),
        created,
        text_omitted: false,
        ranges: vec![r],
    }
}

fn page(entries: Vec<LineLogEntry>, next: Option<&str>) -> LineLogResponse {
    LineLogResponse {
        entries,
        next: next.map(String::from),
        ..Default::default()
    }
}

/// Three entries over two pages: an edit, a rename and the creation.
fn history() -> Vec<LineLogResponse> {
    vec![
        page(
            vec![
                entry(
                    3,
                    "src/lib.rs",
                    None,
                    false,
                    part(
                        2,
                        2,
                        lines(&["    one;\n", "}\n"]),
                        lines(&["    1;\n", "}\n"]),
                    ),
                ),
                entry(
                    2,
                    "src/lib.rs",
                    Some("src/old.rs"),
                    false,
                    part(
                        4,
                        2,
                        lines(&["    uno;\n", "}\n"]),
                        lines(&["    one;\n", "}\n"]),
                    ),
                ),
            ],
            Some("p1"),
        ),
        page(
            vec![entry(
                1,
                "src/old.rs",
                None,
                true,
                part(0, 4, vec![], lines(&["    uno;\n", "}"])),
            )],
            None,
        ),
    ]
}

#[test]
fn entries_print_with_the_range_of_their_diff() {
    let env = Env::new(Some(history()));
    let out = env.run(&["log", "-L", "2,3:src/lib.rs", &env.head.to_string()]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let edit = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -2,2 +2,2 @@
-    one;
+    1;
 }
";
    assert!(stdout.contains(edit), "{stdout}");
    let rename = "\
diff --git a/src/old.rs b/src/lib.rs
--- a/src/old.rs
+++ b/src/lib.rs
@@ -4,2 +2,2 @@
";
    assert!(stdout.contains(rename), "{stdout}");
    let created = "\
diff --git a/src/old.rs b/src/old.rs
--- /dev/null
+++ b/src/old.rs
@@ -0,0 +4,2 @@
+    uno;
+}
\\ No newline at end of file
";
    assert!(stdout.contains(created), "{stdout}");
    // Each entry has leep log's header, newest first.
    let at = |n: u8| stdout.find(&format!("    change {n}")).unwrap();
    assert!(at(3) < at(2) && at(2) < at(1), "{stdout}");
    assert!(stdout.contains("Author: ada"), "{stdout}");
    // Two requests, the second with the first's cursor.
    let asked = env.asked();
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked[0].contains("path=src%2Flib.rs") && asked[0].contains("start=2&end=3"));
    assert!(!asked[0].contains("after=") && asked[1].contains("after=p1"));
}

#[test]
fn n_limits_the_entries_and_json_carries_the_cursor() {
    let env = Env::new(Some(history()));
    let out = env.run(&["--json", "log", "-n", "1", "-L", "2,+2:src/lib.rs"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let entries = v["entries"].as_array().unwrap();
    // The canned page has two entries; the client keeps the one asked for.
    assert_eq!(entries.len(), 1, "{v}");
    assert_eq!(v["next"], "p1");
    let e = &entries[0];
    assert_eq!(e["subject"], "change 3");
    assert_eq!(e["path"], "src/lib.rs");
    assert_eq!(e["ranges"][0]["old_start"], 2);
    assert!(e["patch"]
        .as_str()
        .unwrap()
        .starts_with("diff --git a/src/lib.rs"));
    assert!(e["id"].is_string() && e["changeset"]["author"] == "ada");
    let asked = env.asked();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].contains("limit=1") && asked[0].contains("start=2&end=3"));
    // `--after` goes on from there.
    let out = env.run(&["--json", "log", "--after", "p1", "-L", "2,3:src/lib.rs"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["entries"][0]["created"], true, "{v}");
    assert!(v.get("next").is_none());
}

#[test]
fn a_name_is_resolved_to_its_lines() {
    let env = Env::new(Some(history()));
    let asked = |args: &[&str]| -> (Output, Option<String>) {
        let before = env.asked().len();
        let out = env.run(args);
        (out, env.asked().get(before).cloned())
    };
    // `fn a`, by its bare name, `kind name` and full path.
    for name in ["a", "fn a"] {
        let (out, q) = asked(&["log", "-L", &format!(":{name}:src/lib.rs")]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert!(q.unwrap().contains("start=1&end=3"));
    }
    // The doc comment is part of `fn b`; `impl S > fn b` is another item.
    let (out, q) = asked(&["log", "-L", ":fn b:src/lib.rs"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(q.unwrap().contains("start=5&end=8"));
    let (out, q) = asked(&["log", "-L", ":impl S > fn b:src/lib.rs"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(q.unwrap().contains("start=17&end=17"));
    // Two items named `b`, and two `twin`s: refused with the list.
    let (out, q) = asked(&["log", "-L", ":b:src/lib.rs"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert!(q.is_none());
    let err = text(&out.stderr);
    assert!(
        err.contains("names 2 items") && err.contains("fn b (lines 5-8)"),
        "{err}"
    );
    assert!(err.contains("impl S > fn b (lines 17-17)"), "{err}");
    let (out, _) = asked(&["log", "-L", ":twin:src/lib.rs"]);
    assert!(text(&out.stderr).contains("names 2 items"));
    // No such item, a file that is not Rust, a missing file.
    let (out, q) = asked(&["log", "-L", ":nope:src/lib.rs"]);
    assert!(!out.status.success() && q.is_none());
    assert!(text(&out.stderr).contains("no item of src/lib.rs is named nope"));
    let (out, q) = asked(&["log", "-L", ":x:README.md"]);
    assert!(!out.status.success() && q.is_none());
    assert!(
        text(&out.stderr).contains("Rust (.rs) files only"),
        "{}",
        text(&out.stderr)
    );
    let (out, q) = asked(&["log", "-L", ":x:src/missing.rs"]);
    assert!(!out.status.success() && q.is_none());
}

#[test]
fn bad_forms_and_other_flags_are_refused() {
    let env = Env::new(Some(history()));
    for bad in ["3", "0,2:f", "3,2:f", "a,b:f", "3,-2:f", ":f", ":n:"] {
        let out = env.run(&["log", "-L", bad]);
        assert_eq!(out.status.code(), Some(2), "{bad}: {}", text(&out.stderr));
        assert!(text(&out.stderr).contains("-L takes"), "{bad}");
    }
    for flag in [
        &["--path", "x"][..],
        &["--author", "a"],
        &["--graph"],
        &["--oneline"],
    ] {
        let out = env.run(&[&["log", "-L", "1,2:f"][..], flag].concat());
        assert!(!out.status.success(), "{flag:?}");
    }
    assert!(env.asked().is_empty());
}

#[test]
fn an_older_server_is_told_apart() {
    let env = Env::new(None);
    let out = env.run(&["log", "-L", "1,2:src/lib.rs"]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(
        err.contains("no history of lines") && err.contains("newer leep-server"),
        "{err}"
    );
    assert!(env.asked().is_empty());
}

#[test]
fn a_cursor_that_does_not_move_on_stops_the_client() {
    let mut pages = history();
    pages[1].next = Some("p1".into());
    let env = Env::new(Some(pages));
    let out = env.run(&["log", "-L", "2,3:src/lib.rs"]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("a page cursor it had already given"),
        "{}",
        text(&out.stderr)
    );
    // What came is still printed, and the same cursor was sent only once.
    assert!(text(&out.stdout).contains("    change 1"));
    assert_eq!(env.asked().len(), 2);
}

#[test]
fn stops_are_noted() {
    let mut pages = history();
    pages[1].stops = vec![
        LineLogStop {
            changeset: info(1, "x").id,
            reason: "not_text".into(),
        },
        LineLogStop {
            changeset: info(1, "x").id,
            reason: "new_reason\u{1b}[31m".into(),
        },
    ];
    let env = Env::new(Some(pages));
    let out = env.run(&["log", "-L", "2,3:src/lib.rs"]);
    assert!(out.status.success());
    let err = text(&out.stderr);
    assert!(err.contains("ends at") && err.contains("not text"), "{err}");
    // A reason this client does not know is printed as it is, escaped.
    assert!(err.contains("new_reason\\u{1b}[31m"), "{err}");
}

/// A stop two pages carry (a version the server put back at a page's end)
/// is printed once, and listed once in `--json`.
#[test]
fn a_stop_on_two_pages_is_noted_once() {
    let mut pages = history();
    let stop = LineLogStop {
        changeset: info(1, "x").id,
        reason: "too_many_parents".into(),
    };
    pages[0].stops = vec![stop.clone()];
    pages[1].stops = vec![stop];
    let env = Env::new(Some(pages));
    let out = env.run(&["log", "-L", "2,3:src/lib.rs"]);
    assert!(out.status.success());
    let err = text(&out.stderr);
    assert_eq!(err.matches("ends at").count(), 1, "{err}");
    assert!(err.contains("past its fourth"), "{err}");
    let out = env.run(&["--json", "log", "-L", "2,3:src/lib.rs"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["stops"].as_array().unwrap().len(), 1, "{v}");
}

#[test]
fn messages_and_paths_are_escaped() {
    let mut e = entry(
        4,
        "src/a\tb.rs",
        None,
        false,
        part(1, 1, lines(&["x\n"]), lines(&["y\n"])),
    );
    e.changeset.changeset.message = "evil \u{1b}[2J title\n".into();
    let env = Env::new(Some(vec![page(vec![e], None)]));
    let out = env.run(&["log", "-L", "1,1:src/lib.rs"]);
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!stdout.contains('\u{1b}'), "{stdout:?}");
    assert!(
        stdout.contains("diff --git \"a/src/a\\tb.rs\" \"b/src/a\\tb.rs\""),
        "{stdout}"
    );
}

#[test]
fn an_entry_without_its_text_names_the_change() {
    let mut e = entry(5, "src/lib.rs", None, false, part(1, 1, vec![], vec![]));
    e.text_omitted = true;
    e.ranges[0].old_lines = 20_000;
    e.ranges[0].new_lines = 20_000;
    let env = Env::new(Some(vec![page(vec![e.clone()], None)]));
    let out = env.run(&["log", "-L", "1,2:src/lib.rs"]);
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let id = &e.changeset.id.to_string()[..12];
    assert!(
        stdout.contains(&format!(
            "src/lib.rs: lines -1,20000 +1,20000 changed; the text is left out, too large to send\n\
             see it with: leep diff {id} -- src/lib.rs\n"
        )),
        "{stdout}"
    );
    assert!(!stdout.contains("diff --git"));
    let out = env.run(&["--json", "log", "-L", "1,2:src/lib.rs"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["entries"][0]["text_omitted"], true);
    assert!(v["entries"][0].get("patch").is_none());
}

/// A cursor the server gave earlier in the command, not only the last one,
/// stops the client.
#[test]
fn a_cursor_seen_before_stops_the_client() {
    let mut pages = history();
    pages[1].next = Some("p2".into());
    pages.push(page(vec![], Some("p1")));
    let env = Env::new(Some(pages));
    let out = env.run(&["log", "-L", "2,3:src/lib.rs"]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("a page cursor it had already given"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(env.asked().len(), 3);
}

/// Output that ends at -n while the server has more says so, and how to
/// go on.
#[test]
fn more_changes_past_n_are_noted() {
    let env = Env::new(Some(history()));
    let out = env.run(&["log", "-n", "2", "-L", "2,3:src/lib.rs"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("there may be more changes to these lines than the 2 shown")
            && err.contains("--after p1"),
        "{err}"
    );
    let out = env.run(&["log", "-L", "2,3:src/lib.rs"]);
    assert!(!text(&out.stderr).contains("more changes"));
}

/// A left-out text's command quotes a path a shell would split, and names
/// both paths across a rename.
#[test]
fn a_left_out_text_names_a_command_that_runs() {
    let mut e = entry(
        5,
        "src/my lib.rs",
        Some("src/old.rs"),
        false,
        part(1, 1, vec![], vec![]),
    );
    e.text_omitted = true;
    let env = Env::new(Some(vec![page(vec![e.clone()], None)]));
    let out = env.run(&["log", "-L", "1,2:src/lib.rs"]);
    let id = &e.changeset.id.to_string()[..12];
    assert!(
        text(&out.stdout).contains(&format!("leep diff {id} -- src/old.rs 'src/my lib.rs'")),
        "{}",
        text(&out.stdout)
    );
}

/// `:NAME:FILE` reads the file as what follows the last colon; when that
/// is not found and the argument holds more colons, the hint says how to
/// name such a file.
#[test]
fn a_file_with_a_colon_is_pointed_to_the_line_form() {
    let env = Env::new(Some(history()));
    let out = env.run(&["log", "-L", ":fn a:src/a:b.rs"]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(
        err.contains("a file whose name holds a colon needs -L START,END:FILE"),
        "{err}"
    );
    // Neither a plain file nor a name with `::` in it gets the hint.
    for arg in [
        ":fn a:src/missing.rs",
        ":impl fmt::Display for X > fn fmt:src/missing.rs",
    ] {
        let out = env.run(&["log", "-L", arg]);
        assert!(!out.status.success(), "{arg}");
        assert!(!text(&out.stderr).contains("holds a colon"), "{arg}");
    }
}

/// An entry's lines are shown escaped for a person (colour on stands in
/// for a terminal) and as sent into a pipe, with the note once.
#[test]
fn an_entrys_lines_are_shown_escaped_on_a_terminal() {
    let e = entry(
        6,
        "src/lib.rs",
        None,
        false,
        part(
            1,
            1,
            lines(&["a\u{1b}[2Jb\n"]),
            lines(&["c\u{202e}d\u{e0041}\n"]),
        ),
    );
    let env = Env::new(Some(vec![page(vec![e], None)]));
    let out = env.run(&["--color=always", "log", "-L", "1,1:src/lib.rs"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("a\\u{1b}[2Jb") && stdout.contains("c\\u{202e}d\\u{e0041}"),
        "{stdout:?}"
    );
    assert!(!stdout.contains('\u{202e}') && !stdout.contains("\u{1b}[2J"));
    assert_eq!(text(&out.stderr).matches("are shown as").count(), 1);
    let out = env.run(&["log", "-L", "1,1:src/lib.rs"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("-a\u{1b}[2Jb\n+c\u{202e}d\u{e0041}\n"),
        "{stdout:?}"
    );
    assert!(!text(&out.stderr).contains("are shown as"));
}

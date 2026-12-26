//! A file's lines as a person is shown them: on a terminal or with colour
//! on (`--color=always` stands in for a terminal here), `diff`, `show -p`,
//! `review show --diff`, `blame` and `cat` (and `log -L`, in
//! tests/log_lines.rs) show control and invisible characters escaped by
//! the table search uses
//! (`fmt::content_hidden`), and say so once on stderr. Into a pipe, and in
//! `--json`, the bytes stay as stored, so a patch still applies.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::api::{ReviewRequest, ReviewRequestEntry, ReviewRequestState};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath};

/// Lines with control and invisible characters, with ordinary ones around
/// them: a byte order mark (kept on line 1), an OSC and a CSI sequence, a
/// bidi override and isolate, a zero width space and a tag character, a
/// CR inside a line (and one ending it), and plain text with a tab.
const LINES: &[&str] = &[
    "\u{feff}fn main() {}",
    "a\u{1b}]0;title\u{7}b",
    "c\u{1b}[2Jd",
    "e\u{202e}f\u{2066}g",
    "h\u{200b}i\u{e0041}j",
    "before\rafter\r",
    "ok é 名前 🦀\tz",
];
const NOTE: &str = "control and invisible characters in file lines are shown as";

fn body() -> String {
    LINES.iter().map(|l| format!("{l}\n")).collect()
}

struct Leep {
    cache: tempfile::TempDir,
}

impl Leep {
    fn run(&self, dir: &Path, args: &[&str]) -> Output {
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
            .env("PAGER", "cat")
            .args(args)
            .output()
            .unwrap()
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// `out` without the colours leep itself writes (`ESC [ digits m`).
fn uncoloured(out: &str) -> String {
    let mut s = String::new();
    let mut rest = out;
    while let Some(i) = rest.find("\u{1b}[") {
        s.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let n = after.find(|c: char| !c.is_ascii_digit()).unwrap_or(0);
        if after[n..].starts_with('m') {
            rest = &after[n + 1..];
        } else {
            s.push_str("\u{1b}[");
            rest = after;
        }
    }
    s.push_str(rest);
    s
}

/// The characters of `out` the table escapes, besides
/// line ends, tabs, a CR before a line end and the byte order mark that
/// starts the file (`LINES[0]`).
fn unescaped(out: &str) -> Vec<char> {
    let mut found = Vec::new();
    for line in out.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        for (i, c) in line.char_indices() {
            let bom = line[i..].starts_with(LINES[0]);
            if !bom && c != '\t' && leep_cli::fmt::content_hidden(c) {
                found.push(c);
            }
        }
    }
    found
}

fn setup() -> (Leep, Mock, tempfile::TempDir, ChangesetId, ChangesetId) {
    let leep = Leep {
        cache: tempfile::tempdir().unwrap(),
    };
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let id = {
        let mut d = mock.data.lock().unwrap();
        let body = body();
        let h = Hash::of_blob(body.as_bytes());
        d.blobs.insert(h, body.as_bytes().to_vec());
        let changes = [(
            RepoPath::new("x.rs").unwrap(),
            FileChange::Modify {
                content: h,
                kind: FileKind::Regular,
                size: body.len() as u64,
            },
        )]
        .into();
        let id = d.insert(Changeset {
            parents: vec![root],
            author: "ada".into(),
            timestamp: 2,
            message: "add x".into(),
            changes,
            extra: Default::default(),
        });
        d.refs.insert("side".into(), id);
        d.blame_lines = Some(LINES.iter().map(|l| l.to_string()).collect());
        d.review_requests.push(ReviewRequestEntry {
            request: ReviewRequest {
                id: 4,
                changeset: id,
                target_ref: "main".into(),
                requester: "bo".into(),
                reviewers: vec!["cy".into()],
                message: String::new(),
                created: 0,
                state: ReviewRequestState::Open,
                closed: None,
                landed_as: None,
            },
            created_by: None,
            title: Some("add x".into()),
            approved_by: vec![],
            rejected_by: vec![],
            paths: vec![RepoPath::new("x.rs").unwrap()],
            changed: 1,
            outcome: None,
            verdicts: Vec::new(),
            closed_reason: None,
            superseded_by: None,
        });
        id
    };
    let wc = tempfile::tempdir().unwrap();
    let out = leep.run(wc.path(), &["--server", &mock.url, "init", "."]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    (leep, mock, wc, root, id)
}

#[test]
fn file_lines_are_shown_escaped_to_a_person_and_stored_bytes_elsewhere() {
    let (leep, _mock, wc, root, id) = setup();
    let (root, id) = (root.to_string(), id.to_string());
    let table: &[&[&str]] = &[
        &["diff", &root, &id],
        &["show", "-p", &id],
        &["review", "show", "--diff", "#4"],
        &["blame", &id, "x.rs"],
    ];
    for args in table {
        // For a person.
        let shown = leep.run(wc.path(), &[&["--color=always"][..], args].concat());
        assert!(shown.status.success(), "{args:?}: {}", text(&shown.stderr));
        let out = uncoloured(&text(&shown.stdout));
        assert_eq!(unescaped(&out), Vec::<char>::new(), "{args:?}: {out:?}");
        for escaped in [
            "a\\u{1b}]0;title\\u{7}b",
            "c\\u{1b}[2Jd",
            "e\\u{202e}f\\u{2066}g",
            "h\\u{200b}i\\u{e0041}j",
            "before\\rafter\r\n",
            "ok é 名前 🦀\tz",
            "\u{feff}fn main() {}",
        ] {
            assert!(out.contains(escaped), "{args:?}: {escaped:?} in {out:?}");
        }
        let err = text(&shown.stderr);
        assert_eq!(err.matches(NOTE).count(), 1, "{args:?}: {err}");
        // Into a pipe: the stored bytes, no note.
        let piped = leep.run(wc.path(), args);
        assert!(piped.status.success(), "{args:?}: {}", text(&piped.stderr));
        let out = text(&piped.stdout);
        for line in LINES {
            assert!(out.contains(line), "{args:?}: {line:?} in {out:?}");
        }
        assert!(!text(&piped.stderr).contains(NOTE), "{args:?}");
        // --json: as stored, and no note even with colour asked for.
        let json = leep.run(
            wc.path(),
            &[&["--json", "--color=always"][..], args].concat(),
        );
        assert!(json.status.success(), "{args:?}: {}", text(&json.stderr));
        assert!(!text(&json.stderr).contains(NOTE), "{args:?}");
    }
}

/// `cat` for a person shows a text file escaped, unpaged, and refuses a
/// binary one unless `--raw`; into a pipe it writes the bytes.
#[test]
fn cat_shows_text_escaped_and_refuses_binary_on_a_terminal() {
    let (leep, mock, wc, _root, id) = setup();
    let id = id.to_string();
    let shown = leep.run(wc.path(), &["--color=always", "cat", &id, "x.rs"]);
    assert!(shown.status.success(), "{}", text(&shown.stderr));
    let out = text(&shown.stdout);
    assert_eq!(unescaped(&out), Vec::<char>::new(), "{out:?}");
    assert!(out.starts_with("\u{feff}fn main() {}\n"), "{out:?}");
    assert!(out.contains("c\\u{1b}[2Jd\n") && out.contains("before\\rafter\r\n"));
    assert_eq!(text(&shown.stderr).matches(NOTE).count(), 1);
    let piped = leep.run(wc.path(), &["cat", &id, "x.rs"]);
    assert_eq!(piped.stdout, body().as_bytes());
    assert!(!text(&piped.stderr).contains(NOTE));
    // A binary file.
    let bin: &[u8] = b"\x7fELF\0\x1b[2J";
    let bin_id = {
        let mut d = mock.data.lock().unwrap();
        let h = Hash::of_blob(bin);
        d.blobs.insert(h, bin.to_vec());
        let changes = [(
            RepoPath::new("b.bin").unwrap(),
            FileChange::Modify {
                content: h,
                kind: FileKind::Regular,
                size: bin.len() as u64,
            },
        )]
        .into();
        d.insert(Changeset {
            parents: vec![],
            author: "ada".into(),
            timestamp: 3,
            message: "bin".into(),
            changes,
            extra: Default::default(),
        })
        .to_string()
    };
    let refused = leep.run(wc.path(), &["--color=always", "cat", &bin_id, "b.bin"]);
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused.stderr));
    assert!(refused.stdout.is_empty());
    let err = text(&refused.stderr);
    assert!(
        err.contains("binary file") && err.contains("--raw"),
        "{err}"
    );
    let raw = leep.run(
        wc.path(),
        &["--color=always", "cat", "--raw", &bin_id, "b.bin"],
    );
    assert!(raw.status.success());
    assert_eq!(raw.stdout, bin);
    let piped = leep.run(wc.path(), &["cat", &bin_id, "b.bin"]);
    assert_eq!(piped.stdout, bin);
}

/// A patch written to a pipe applies and rebuilds the file byte for byte.
#[test]
fn a_piped_patch_still_applies() {
    let (leep, _mock, wc, root, id) = setup();
    let patch = leep.run(wc.path(), &["diff", &root.to_string(), &id.to_string()]);
    assert!(patch.status.success(), "{}", text(&patch.stderr));
    let file = wc.path().join("x.patch");
    std::fs::write(&file, &patch.stdout).unwrap();
    let out = leep.run(wc.path(), &["apply", "x.patch"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        std::fs::read(wc.path().join("x.rs")).unwrap(),
        body().as_bytes()
    );
}

/// Search escapes everywhere, as before, now with the invisible characters
/// too; a byte order mark first in the file stays.
#[test]
fn search_shows_the_same_table_on_a_pipe() {
    let (leep, _mock, wc, _root, id) = setup();
    let out = leep.run(wc.path(), &["search", "a", "--rev", &id.to_string()]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = text(&out.stdout);
    assert!(out.contains("x.rs:1:\u{feff}fn main() {}"), "{out:?}");
    assert!(out.contains("x.rs:2:a\\u{1b}]0;title\\u{7}b"), "{out:?}");
    // The mock's search drops the line's final CR; the one inside shows.
    assert!(out.contains("x.rs:6:before\\rafter"), "{out:?}");
    assert_eq!(unescaped(&out), Vec::<char>::new(), "{out:?}");
    let out = leep.run(wc.path(), &["search", "h", "--rev", &id.to_string()]);
    let out = text(&out.stdout);
    assert!(out.contains("x.rs:5:h\\u{200b}i\\u{e0041}j"), "{out:?}");
    assert_eq!(unescaped(&out), Vec::<char>::new(), "{out:?}");
}

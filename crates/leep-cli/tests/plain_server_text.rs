//! Text from the server reaches the terminal plainly: an escape sequence,
//! a carriage return or a bidi override in a field is shown escaped, not
//! obeyed, while ordinary text (accents, CJK, emoji) and `--json` stay as
//! they are. One row per command and the fields it prints, so a site that
//! is left out shows as a missing row. Server error texts are checked where
//! they arrive (`client.rs`, `server_error_text_is_made_safe_where_it_arrives`).
//! The mock serves no sessions, agents, checks, events, stashes or tokens,
//! so `session`, `agent`, `checks`, `watch`, `stash`, `auth` and `upgrade`
//! have no row here.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::api::{ReviewRequest, ReviewRequestEntry, ReviewRequestState};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RefLogEntry, RepoPath};

/// What a field holds: a terminal escape, a bell, a carriage return, a
/// right-to-left override, then ordinary text that must come out whole.
const HOSTILE: &str = "x\u{1b}[31mred\u{7}\rcr\u{202e}rev";
const ORDINARY: &str = "é 名前 🦀";

fn field() -> String {
    format!("{HOSTILE} {ORDINARY}")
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
            .args(args)
            .output()
            .unwrap()
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// A character a terminal would act on rather than show.
fn obeyed(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t')
        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}')
}

/// A changeset whose author, agent model, message and one path carry
/// [`field`], on top
/// of `parent`, held by ref `side`.
fn hostile_changeset(mock: &Mock, parent: ChangesetId) -> (ChangesetId, String) {
    let path = format!("dir/{}.txt", field().replace('/', "_"));
    let body = format!("plain\nneedle {} end\n", field());
    let mut d = mock.data.lock().unwrap();
    let h = Hash::of_blob(body.as_bytes());
    d.blobs.insert(h, body.as_bytes().to_vec());
    let mut changes = std::collections::BTreeMap::new();
    changes.insert(
        RepoPath::new(path.clone()).unwrap(),
        FileChange::Modify {
            content: h,
            kind: FileKind::Regular,
            size: body.len() as u64,
        },
    );
    let id = d.insert(Changeset {
        parents: vec![parent],
        author: field(),
        timestamp: 2,
        message: format!("{}\n\nbody {}", field(), field()),
        changes,
        extra: [("agent.model".to_string(), field())].into(),
    });
    d.refs.insert("side".into(), id);
    (id, path)
}

#[test]
fn server_text_is_shown_plainly_in_every_command() {
    let leep = Leep {
        cache: tempfile::tempdir().unwrap(),
    };
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let (bad, path) = hostile_changeset(&mock, root);
    {
        let mut d = mock.data.lock().unwrap();
        let name = format!("evil-{}", field());
        d.refs.insert(name.clone(), root);
        d.reflog.push(RefLogEntry {
            seq: 1,
            name,
            old: None,
            new: Some(root),
            time: 1_760_000_001,
            actor: Some(field()),
            operation: field(),
            message: Some(field()),
            land_id: None,
            land_changeset: None,
        });
        d.review_requests.push(ReviewRequestEntry {
            request: ReviewRequest {
                id: 4,
                changeset: bad,
                target_ref: "main".into(),
                requester: field(),
                reviewers: vec![field()],
                message: format!("{}\nsecond {}", field(), field()),
                created: 0,
                state: ReviewRequestState::Open,
                closed: None,
                landed_as: None,
            },
            created_by: None,
            title: Some(field()),
            approved_by: vec![field()],
            rejected_by: vec![],
            paths: vec![RepoPath::new(path.clone()).unwrap()],
            changed: 1,
            outcome: None,
            verdicts: Vec::new(),
            closed_reason: None,
            superseded_by: None,
        });
    }
    let wc = tempfile::tempdir().unwrap();
    let out = leep.run(wc.path(), &["--server", &mock.url, "init", "."]);
    assert!(out.status.success(), "{}", text(&out.stderr));

    let id = bad.to_string();
    let root = root.to_string();
    // (command, the fields of the hostile data it prints)
    let table: &[(&[&str], &str)] = &[
        (&["log", "-n", "1", &id], "author, subject"),
        (&["show", &id], "author, message, path"),
        (&["diff", "--stat", &root, &id], "path"),
        (&["search", "needle", "--rev", &id], "path, matched line"),
        (&["blame", "--who", &id, &path], "author, agent model"),
        (&["reflog"], "actor, operation, ref name, message"),
        (&["refs"], "ref name"),
        (&["branch"], "ref name"),
        (
            &["review", "show", "#4"],
            "requester, reviewers, message, title, approvers, path, author",
        ),
    ];
    // A patch prints the file's lines as they are; its header quotes the
    // path as git does, in octal bytes.
    let patch = leep.run(wc.path(), &["diff", &root, &id]);
    assert!(patch.status.success(), "{}", text(&patch.stderr));
    let patch = text(&patch.stdout);
    let header: Vec<&str> = patch
        .lines()
        .filter(|l| l.starts_with("+++ ") || l.starts_with("--- "))
        .collect();
    assert_eq!(header.len(), 2, "{patch}");
    for l in &header {
        assert!(!l.chars().any(obeyed), "{l:?}");
    }
    assert!(
        header[1].contains("\\342\\200\\256rev é 名前 🦀"),
        "{patch}"
    );

    for (args, fields) in table {
        let out = leep.run(wc.path(), args);
        let both = format!("{}{}", text(&out.stdout), text(&out.stderr));
        assert!(out.status.success(), "{args:?}: {both}");
        let raw: Vec<char> = both.chars().filter(|&c| obeyed(c)).collect();
        assert!(
            raw.is_empty(),
            "{args:?} ({fields}) printed {raw:?}:\n{both}"
        );
        assert!(both.contains(ORDINARY), "{args:?} ({fields}):\n{both}");
        assert!(both.contains("\\u{202e}"), "{args:?} ({fields}):\n{both}");

        // `--json` carries the server's text as it is.
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        let out = leep.run(wc.path(), &json_args);
        assert!(out.status.success(), "{json_args:?}: {}", text(&out.stderr));
        let v: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{json_args:?}: {e}: {}", text(&out.stdout)));
        assert!(
            strings(&v).any(|s| s.contains(HOSTILE)),
            "{json_args:?}: {v}"
        );
    }
}

/// Every string in a JSON value, keys included.
fn strings(v: &serde_json::Value) -> Box<dyn Iterator<Item = &str> + '_> {
    use serde_json::Value;
    match v {
        Value::String(s) => Box::new(std::iter::once(s.as_str())),
        Value::Array(a) => Box::new(a.iter().flat_map(strings)),
        Value::Object(o) => Box::new(
            o.iter()
                .flat_map(|(k, v)| std::iter::once(k.as_str()).chain(strings(v))),
        ),
        _ => Box::new(std::iter::empty()),
    }
}

/// Hebrew with its right-to-left mark prints as it is, in a subject and in
/// a matched line, and so does a file with CRLF line ends. The server
/// splits a file's lines at `\n` and drops a `\r` before it, so a final `\r`
/// arrives only from a line that ended `\r\r\n`; it is kept, as the file has
/// it.
#[test]
fn ordinary_right_to_left_text_and_crlf_files_print_as_before() {
    let leep = Leep {
        cache: tempfile::tempdir().unwrap(),
    };
    let mock = Mock::start();
    let root = mock.seed(None, &[("a.txt", "one\n", FileKind::Regular)], &[]);
    let subject = "תיקון \u{200f}באג בקובץ";
    let body = "first needle\r\nשלום \u{200f}needle עולם\r\nend needle\r\r\nother\r\n";
    let rtl = mock.seed_as(
        "main",
        subject,
        Some(root),
        &[("crlf.txt", body, FileKind::Regular)],
        &[],
    );
    let wc = tempfile::tempdir().unwrap();
    let out = leep.run(wc.path(), &["--server", &mock.url, "init", "."]);
    assert!(out.status.success(), "{}", text(&out.stderr));

    let out = leep.run(wc.path(), &["log", "-n", "1", &rtl.to_string()]);
    assert!(text(&out.stdout).contains(subject), "{}", text(&out.stdout));
    let out = leep.run(wc.path(), &["search", "needle"]);
    assert_eq!(
        text(&out.stdout),
        "crlf.txt:1:first needle\n\
         crlf.txt:2:שלום \u{200f}needle עולם\n\
         crlf.txt:3:end needle\r\n"
    );
}

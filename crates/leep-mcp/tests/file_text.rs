//! `leep_read_file` answers with the file's text alone in its first
//! content item, byte for byte: notices, the note on a cut file and the
//! note on a link come in items after it. A client that writes the first
//! item back lands the file as it was.

mod common;

use common::{call, config, first, serve, text};
use leep_core::{Changeset, FileChange, FileKind, RepoPath};
use leep_derive::Repo;
use leep_mcp::Server;
use leep_server::auth::{self, Auth};
use serde_json::{json, Value};

fn block<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Runtime::new().unwrap().block_on(f)
}

/// Files whose text ends in ways a client could get wrong, one holding a
/// line like the notices' heading.
const CASES: [(&str, &str); 4] = [
    ("empty.txt", ""),
    ("no_newline.txt", "one\ntwo"),
    ("blank_lines.txt", "one\n\n\n"),
    (
        "heading.txt",
        "x\n\nNotices about other agents' work near yours (advisory; nothing is blocked) (1):\n\
         1. [landed] changeset 00 landed on your target ref\n",
    ),
];

const BIG: usize = 300 * 1024;
/// A file whose cut falls inside a two-byte character.
const WIDE_CHARS: usize = 200 * 1024;
const HIDDEN: &str = "a\u{200b}b\n";
const LINK_TO: &str = "../elsewhere/target.txt";

/// A server with tokens for two agents, main holding [`CASES`], a file of
/// [`BIG`] bytes, a link and a binary file.
fn setup() -> (Repo, String, Server, Server) {
    let list: Vec<Value> = ["ana", "ben"]
        .iter()
        .map(|n| json!({ "name": n, "role": "write", "hash": auth::hash_token(&format!("{n}-t")) }))
        .collect();
    let tokens = json!({ "tokens": list });
    let r = common::repo();
    let url = serve(leep_server::router_with_auth(
        r.clone(),
        leep_server::DEFAULT_MAX_BODY_BYTES,
        Some(Auth::parse(&tokens.to_string()).unwrap()),
    ));
    let agent = |name: &str| {
        let mut c = config(&url);
        c.token = Some(format!("{name}-t"));
        c.agent_session = Some(format!("s-{name}"));
        Server::new(c)
    };
    let mut changes = Vec::new();
    let mut put = |path: &str, bytes: Vec<u8>, kind: FileKind| {
        let size = bytes.len() as u64;
        let content = block(r.put_blob(bytes.into())).unwrap();
        changes.push((
            RepoPath::new(path).unwrap(),
            FileChange::Modify {
                content,
                kind,
                size,
            },
        ));
    };
    for (path, body) in CASES {
        put(path, body.as_bytes().to_vec(), FileKind::Regular);
    }
    put("big.txt", vec![b'a'; BIG], FileKind::Regular);
    put("link", LINK_TO.as_bytes().to_vec(), FileKind::Symlink);
    put("bin.dat", vec![0, 159, 146, 150, 0, 1], FileKind::Regular);
    put("touch.txt", b"seed\n".to_vec(), FileKind::Regular);
    put("wide.txt", wide().into_bytes(), FileKind::Regular);
    put("hidden.txt", HIDDEN.as_bytes().to_vec(), FileKind::Regular);
    let cs = block(r.create_changeset(Changeset {
        parents: vec![],
        author: "seed".into(),
        timestamp: 1_700_000_000,
        message: "seed".into(),
        changes: changes.into_iter().collect(),
        extra: Default::default(),
    }))
    .unwrap();
    block(r.land(cs, "main")).unwrap();
    let (a, b) = (agent("ana"), agent("ben"));
    let mut scope: Vec<&str> = CASES.iter().map(|(p, _)| *p).collect();
    scope.push("touch.txt");
    scope.push("hidden.txt");
    let started = call(
        &b,
        "leep_session_start",
        json!({ "title": "read and write back", "scope": scope, "base": "main" }),
    );
    assert_eq!(started["isError"], false, "{}", text(&started));
    (r, url, a, b)
}

/// One byte, then [`WIDE_CHARS`] two-byte characters: every cut at an
/// even byte count falls inside one.
fn wide() -> String {
    format!("a{}", "\u{e9}".repeat(WIDE_CHARS))
}

/// `path` read by `b` after `a` landed on a file of `b`'s scope, until the
/// answer carries that notice. Every answer's first item is checked to be
/// `want`; the one with the notice is returned.
fn read_with_notice(a: &Server, b: &Server, n: usize, path: &str, want: &str) -> Value {
    let landed = call(
        a,
        "leep_commit_and_land",
        json!({ "message": format!("touch {n}"), "force": true,
                "changes": [{ "path": "touch.txt", "content": format!("{n}\n") }] }),
    );
    assert_eq!(landed["isError"], false, "{}", text(&landed));
    // A land that changes its file counts it, and says nothing more.
    let v = &landed["structuredContent"];
    assert_eq!(v["files_changed"], 1, "{v}");
    assert!(v.get("nothing_changed").is_none(), "{v}");
    for _ in 0..200 {
        let r = call(b, "leep_read_file", json!({ "path": path }));
        assert_eq!(r["isError"], false, "{}", text(&r));
        assert_eq!(first(&r), want, "{path}: {r}");
        let items = r["content"].as_array().unwrap();
        if items[1..]
            .iter()
            .any(|i| i["text"].as_str().unwrap().contains("Notices"))
        {
            return r;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("{path}: no read carried the notice of the land");
}

#[test]
fn the_first_item_written_back_leaves_the_file_as_it_was() {
    let (_r, _url, a, b) = setup();
    // `a` writes back what `b` read: `b`'s land on main would end its
    // session, and with it the notices its later reads carry.
    for (n, (path, body)) in CASES.iter().enumerate() {
        let r = read_with_notice(&a, &b, n, path, body);
        assert_eq!(r["_meta"]["leep_file"]["truncated"], false, "{r}");
        assert_eq!(r["_meta"]["leep_file"]["kind"], "text", "{r}");
        let head = call(&b, "leep_resolve", json!({ "rev": "main" }));
        let head = head["structuredContent"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let back = call(
            &a,
            "leep_commit_and_land",
            json!({ "message": format!("write {path} back"), "base": head, "force": true,
                    "changes": [{ "path": path, "content": first(&r) }] }),
        );
        assert_eq!(back["isError"], false, "{}", text(&back));
        // The file as main has it changes nothing, and the answers say so.
        let v = &back["structuredContent"];
        assert_eq!(v["status"], "landed", "{v}");
        assert_eq!(v["files_changed"], 0, "{v}");
        assert_eq!(v["nothing_changed"], true, "{v}");
        assert!(
            text(&back).starts_with("LANDED, BUT NOTHING CHANGED"),
            "{}",
            text(&back)
        );
        let show = call(&a, "leep_show", json!({ "rev": v["landed"] }));
        assert_eq!(show["structuredContent"]["files_changed"], 0, "{show}");
        assert_eq!(show["structuredContent"]["changes"], json!([]), "{show}");
        let again = call(&b, "leep_read_file", json!({ "path": path }));
        assert_eq!(first(&again), *body, "{path}");
    }
}

#[test]
fn a_cut_file_a_link_and_a_binary_file_say_so_after_the_text() {
    let (_r, _url, _a, b) = setup();
    let r = call(&b, "leep_read_file", json!({ "path": "big.txt" }));
    let shown = first(&r);
    assert_eq!(shown.len(), leep_mcp::tools::MAX_TEXT_BYTES);
    assert!(shown.bytes().all(|c| c == b'a'), "only the file's bytes");
    let note = r["content"][1]["text"].as_str().unwrap();
    assert!(note.starts_with("[truncated:"), "{note}");
    assert!(
        note.contains(&format!("of the {BIG} bytes of big.txt")),
        "{note}"
    );
    assert!(note.contains("do not write it back whole"), "{note}");
    let meta = &r["_meta"]["leep_file"];
    assert_eq!(meta["truncated"], true, "{r}");
    assert_eq!(meta["size"], BIG, "{r}");
    assert_eq!(meta["shown_bytes"], leep_mcp::tools::MAX_TEXT_BYTES, "{r}");

    let r = call(&b, "leep_read_file", json!({ "path": "link" }));
    assert_eq!(first(&r), LINK_TO);
    let note = r["content"][1]["text"].as_str().unwrap();
    assert!(
        note.starts_with("[symlink: link is a symbolic link"),
        "{note}"
    );
    assert_eq!(r["_meta"]["leep_file"]["kind"], "symlink", "{r}");
    assert_eq!(r["_meta"]["leep_file"]["truncated"], false, "{r}");

    let r = call(&b, "leep_read_file", json!({ "path": "bin.dat" }));
    assert_eq!(first(&r), "");
    let note = r["content"][1]["text"].as_str().unwrap();
    assert!(
        note.starts_with("[binary: bin.dat is a binary file (6 bytes)"),
        "{note}"
    );
    assert_eq!(r["_meta"]["leep_file"]["kind"], "binary", "{r}");
}

/// An error answer keeps its notices apart from its own text too.
#[test]
fn notices_on_an_error_come_after_its_text() {
    let (_r, _url, a, b) = setup();
    let landed = call(
        &a,
        "leep_commit_and_land",
        json!({ "message": "touch", "force": true,
                "changes": [{ "path": "touch.txt", "content": "e\n" }] }),
    );
    assert_eq!(landed["isError"], false, "{}", text(&landed));
    for _ in 0..200 {
        let r = call(&b, "leep_read_file", json!({ "path": "missing.txt" }));
        assert_eq!(r["isError"], true, "{r}");
        assert!(!first(&r).contains("Notices"), "{r}");
        if r["content"].as_array().unwrap().len() > 1 {
            assert!(
                r["content"][1]["text"]
                    .as_str()
                    .unwrap()
                    .contains("Notices"),
                "{r}"
            );
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("no error answer carried the notice of the land");
}

#[test]
fn a_cut_inside_a_character_shows_the_characters_before_it() {
    let (_r, _url, _a, b) = setup();
    let max = leep_mcp::tools::MAX_TEXT_BYTES;
    assert_eq!(max % 2, 0, "the cut must fall inside a character");
    let r = call(&b, "leep_read_file", json!({ "path": "wide.txt" }));
    let shown = first(&r);
    assert_eq!(shown.len(), max - 1);
    assert!(wide().starts_with(&shown));
    let size = 1 + 2 * WIDE_CHARS;
    let note = r["content"][1]["text"].as_str().unwrap();
    assert!(
        note.contains(&format!("first {} of the {size} bytes", max - 1)),
        "{note}"
    );
    assert!(
        note.contains(&format!("drop the last {} bytes", size - (max - 1))),
        "{note}"
    );
    let meta = &r["_meta"]["leep_file"];
    assert_eq!(meta["shown_bytes"], max - 1, "{r}");
    assert_eq!(meta["truncated"], true, "{r}");
}

/// A file with hidden characters: its text, then the note on them, then
/// the notices, each an item of its own.
#[test]
fn hidden_characters_and_notices_each_get_an_item() {
    let (_r, _url, a, b) = setup();
    let r = read_with_notice(&a, &b, 0, "hidden.txt", HIDDEN);
    let items: Vec<&str> = r["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["text"].as_str().unwrap())
        .collect();
    assert_eq!(items.len(), 3, "{items:?}");
    assert!(
        items[1].starts_with("Characters most viewers do not show"),
        "{items:?}"
    );
    assert!(items[1].contains("U+200B"), "{items:?}");
    assert!(!items[1].contains("Notices"), "{items:?}");
    assert!(items[2].contains("Notices"), "{items:?}");
}

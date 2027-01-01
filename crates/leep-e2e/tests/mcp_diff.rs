//! The MCP `leep_diff` tool prints what `leep diff FROM TO` prints for the
//! same two revisions (ADR 0142): one tree with every kind of change is
//! landed with the CLI, then diffed by `leep` and by the real `leep-mcp`
//! binary over stdio, with renames off and on.
#![cfg(unix)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use common::*;
use serde_json::{json, Value};

enum Kind {
    File,
    Exec,
    Link,
}

use Kind::*;

type Spec = (&'static str, Kind, &'static [u8]);

const TEN: &[u8] = b"1 a\n2 b\n3 c\n4 d\n5 e\n6 f\n7 g\n8 h\n9 i\n10 j\n";
const TEN_EDITED: &[u8] = b"1 a\n2 b\n3 c\n4 d\n5 E\n6 f\n7 g\n8 h\n9 i\n10 j\n";

fn before() -> Vec<Spec> {
    vec![
        ("mod.txt", File, b"1 one\n2 two\n3 three\n"),
        ("gone.txt", File, b"1 gone\n"),
        ("empty_gone", Exec, b""),
        ("flip", File, b"1 x\n"),
        ("ren_exact.txt", File, b"1 same\n2 same\n"),
        ("ren_edit.txt", File, TEN),
        ("link_to_file", Link, b"target"),
        ("file_to_link", File, b"target"),
        ("retarget", Link, b"one"),
        ("bin.dat", File, b"\0\x01"),
        ("gone.bin", File, b"\0gone"),
        ("noeol.txt", File, b"1 a\n2 b"),
        ("crlf.txt", File, b"1 a\r\n2 b\r\n"),
        ("sp ace.txt", File, b"1 x\n"),
        ("tab\there.txt", File, b"1 x\n"),
        ("é.txt", File, b"1 x\n"),
    ]
}

fn after() -> Vec<Spec> {
    vec![
        ("mod.txt", File, b"1 one\n2 TWO\n3 three\n"),
        ("empty_new", File, b""),
        ("flip", Exec, b"1 x\n"),
        ("moved/ren_exact.txt", File, b"1 same\n2 same\n"),
        ("ren_edit2.txt", File, TEN_EDITED),
        ("link_to_file", File, b"target"),
        ("file_to_link", Link, b"target"),
        ("retarget", Link, b"two"),
        ("bin.dat", File, b"\0\x02"),
        ("newbin", File, b"\0new"),
        ("new.txt", File, b"1 new\n"),
        ("run.sh", Exec, b"#!/bin/sh\n"),
        ("noeol.txt", File, b"1 a\n2 c"),
        ("crlf.txt", File, b"1 a\r\n2 B\r\n"),
        ("sp ace.txt", File, b"1 y\n"),
        ("tab\there.txt", File, b"1 y\n"),
        ("é.txt", File, b"1 y\n"),
    ]
}

/// Make `dir` hold exactly `tree` (outside `.leep`).
fn put(dir: &Path, tree: &[Spec]) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.file_name().unwrap() == ".leep" {
            continue;
        }
        if fs::symlink_metadata(&p).unwrap().is_dir() {
            fs::remove_dir_all(&p).unwrap();
        } else {
            fs::remove_file(&p).unwrap();
        }
    }
    for (path, kind, body) in tree {
        let p = dir.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        match kind {
            Link => std::os::unix::fs::symlink(std::str::from_utf8(body).unwrap(), &p).unwrap(),
            File | Exec => {
                fs::write(&p, body).unwrap();
                let mode = if matches!(kind, Exec) { 0o755 } else { 0o644 };
                fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
            }
        }
    }
}

/// The real `leep-mcp` binary, spoken to over stdio.
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    fn start(server: &str, cache: &Path) -> Mcp {
        let mut child = Command::new(bin("leep-mcp"))
            .env("LEEP_SERVER", server)
            .env("LEEP_CACHE_DIR", cache)
            .env("LEEP_AUTHOR", "e2e")
            .env_remove("LEEP_TOKEN")
            .env_remove("LEEP_EXTRA_HEADERS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn_locked()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut m = Mcp {
            child,
            stdin,
            stdout,
            next: 1,
        };
        m.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": { "name": "e2e", "version": "0" } }),
        );
        writeln!(
            m.stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
        )
        .unwrap();
        m
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
        assert_eq!(v["id"], id, "{v}");
        v["result"].clone()
    }

    /// The text `leep_diff` answers for `args`.
    fn diff(&mut self, args: Value) -> String {
        let r = self.request(
            "tools/call",
            json!({ "name": "leep_diff", "arguments": args }),
        );
        assert_eq!(r["isError"], false, "{r}");
        // The diff, then any notices, each an item of its own.
        let items = r["content"].as_array().unwrap();
        let texts: Vec<&str> = items.iter().map(|i| i["text"].as_str().unwrap()).collect();
        texts.join("\n\n")
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_mcp_diff_is_what_leep_diff_prints() {
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let server = Server::start(&stores, tmp.path());
    let leep = Client::new(&server.url, &tmp.path().join("cache"));
    let wc = tmp.path().join("wc");
    fs::create_dir(&wc).unwrap();
    leep.ok(&wc, &["--server", &server.url, "init", "."]);

    let land = |tree: &[Spec], msg: &str| -> String {
        put(&wc, tree);
        leep.ok(&wc, &["commit", "-m", msg]);
        leep.ok(&wc, &["land"]);
        leep.json(&wc, &["log", "-n", "1"])["entries"][0]["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let a = land(&before(), "before");
    let b = land(&after(), "after");

    let mut mcp = Mcp::start(&server.url, &tmp.path().join("cache-mcp"));
    let cases: [(&[&str], Value); 4] = [
        (&["--no-renames"], json!({ "from": a, "to": b })),
        (&[], json!({ "from": a, "to": b, "renames": true })),
        (
            &["--find-renames=100"],
            json!({ "from": a, "to": b, "rename_threshold": 100 }),
        ),
        // `from` left out: the first parent of `to`.
        (&["--no-renames"], json!({ "to": b })),
    ];
    for (flags, args) in cases {
        let mut cli: Vec<&str> = vec!["diff"];
        cli.extend_from_slice(flags);
        cli.extend_from_slice(&[a.as_str(), b.as_str()]);
        let ours = leep.ok(&wc, &cli);
        let tool = mcp.diff(args.clone());
        assert_eq!(tool, ours, "leep {cli:?} and leep_diff {args}");
    }
    // Make sure the tree covered what it is for.
    let all = leep.ok(&wc, &["diff", &a, &b]);
    for needle in [
        "rename from ren_edit.txt\n",
        "similarity index 100%\nrename from ren_exact.txt\n",
        "old mode 100644\nnew mode 100755\n",
        "new file mode 120000\n",
        "deleted file mode 120000\n",
        "Binary files a/bin.dat and b/bin.dat differ\n",
        "Binary files a/gone.bin and /dev/null differ\n",
        "\\ No newline at end of file\n",
        "\"a/tab\\there.txt\"",
        "+++ b/sp ace.txt\t\n",
        "-2 b\r\n",
    ] {
        assert!(all.contains(needle), "{needle:?} not in:\n{all}");
    }
}

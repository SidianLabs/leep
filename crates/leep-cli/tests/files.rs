//! `leep files` through the real binary: the working copy's files from its
//! own records and the disk, with no request, or a revision's from the
//! mock server.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;
use serde_json::Value;

const REG: FileKind = FileKind::Regular;

fn leep(cache: &Path, dir: &Path, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap()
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

fn lines(s: &str) -> Vec<&str> {
    s.lines().collect()
}

/// A working copy of a seeded main, then pointed at an address where no
/// server listens: whatever `leep files` lists without `--rev` it read
/// locally.
fn offline() -> (Mock, tempfile::TempDir, tempfile::TempDir) {
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("a.txt", "a\n", REG),
            ("src/lib.rs", "lib\n", REG),
            ("src/old.rs", "old\n", REG),
            ("docs/x.md", "x\n", REG),
        ],
        &[],
    );
    let cache = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    ok(&leep(
        cache.path(),
        wc.path(),
        &["--server", &mock.url, "init", "."],
    ));
    let config = wc.path().join(".leep/config.json");
    let mut c: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    c["server"] = "http://127.0.0.1:9".into();
    std::fs::write(&config, serde_json::to_vec(&c).unwrap()).unwrap();
    (mock, cache, wc)
}

#[test]
fn the_working_copys_files_are_listed_without_a_server() {
    let (_mock, cache, wc) = offline();
    let root = wc.path();
    std::fs::write(root.join("src/new.rs"), "new\n").unwrap();
    std::fs::write(root.join("a.txt"), "a, longer\n").unwrap();
    std::fs::remove_file(root.join("src/old.rs")).unwrap();
    std::fs::write(root.join(".gitignore"), "*.log\n").unwrap();
    std::fs::write(root.join("build.log"), "ignored\n").unwrap();

    let out = ok(&leep(cache.path(), root, &["files"]));
    assert_eq!(
        lines(&out),
        [
            ".gitignore",
            "a.txt",
            "docs/x.md",
            "src/lib.rs",
            "src/new.rs"
        ]
    );

    let v: Value =
        serde_json::from_str(&ok(&leep(cache.path(), root, &["--json", "files"]))).unwrap();
    assert_eq!(v["rev"], Value::Null);
    assert!(v.get("prefixes").is_none(), "{v}");
    let a = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "a.txt")
        .unwrap();
    assert_eq!(a["size"], 10, "the size on disk now");
    assert_eq!(a["kind"], "regular");

    // Paths are relative to where it runs; a file or a directory.
    let out = ok(&leep(cache.path(), &root.join("src"), &["files", "."]));
    assert_eq!(lines(&out), ["src/lib.rs", "src/new.rs"]);
    let out = ok(&leep(
        cache.path(),
        &root.join("src"),
        &["files", "../docs/x.md", "lib.rs"],
    ));
    assert_eq!(lines(&out), ["docs/x.md", "src/lib.rs"]);
    // A name that only shares a prefix is not inside it.
    std::fs::write(root.join("srcs.txt"), "s\n").unwrap();
    let out = ok(&leep(cache.path(), root, &["files", "src"]));
    assert_eq!(lines(&out), ["src/lib.rs", "src/new.rs"]);
}

#[test]
fn a_revisions_files_come_from_the_server() {
    let mock = Mock::start();
    let root_id = mock.seed(
        None,
        &[("a.txt", "a\n", REG), ("src/lib.rs", "lib\n", REG)],
        &[],
    );
    mock.seed(Some(root_id), &[("src/more.rs", "more\n", REG)], &[]);
    let cache = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let root = wc.path();
    ok(&leep(
        cache.path(),
        root,
        &["--server", &mock.url, "init", "."],
    ));
    std::fs::write(root.join("local.txt"), "not on the server\n").unwrap();

    let out = ok(&leep(cache.path(), root, &["files", "--rev", "main"]));
    assert_eq!(lines(&out), ["a.txt", "src/lib.rs", "src/more.rs"]);
    let out = ok(&leep(
        cache.path(),
        root,
        &["files", "-r", &root_id.to_string(), "src"],
    ));
    assert_eq!(lines(&out), ["src/lib.rs"]);
    let v: Value = serde_json::from_str(&ok(&leep(
        cache.path(),
        root,
        &["--json", "files", "--rev", "main", "src"],
    )))
    .unwrap();
    assert_eq!(v["rev"], mock.data.lock().unwrap().refs["main"].to_string());
    assert_eq!(v["files"].as_array().unwrap().len(), 2, "{v}");
}

#[test]
fn a_sparse_working_copy_lists_its_prefixes_and_says_so() {
    let mock = Mock::start();
    mock.seed(
        None,
        &[("top.txt", "t\n", REG), ("sub/a.txt", "a\n", REG)],
        &[],
    );
    let cache = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let root = wc.path();
    ok(&leep(
        cache.path(),
        root,
        &["--server", &mock.url, "init", "--prefix", "sub", "."],
    ));
    let out = leep(cache.path(), root, &["files"]);
    assert_eq!(lines(&ok(&out)), ["sub/a.txt"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("holds only sub"), "{err}");
    assert!(err.contains("`leep files --rev @`"), "{err}");
    let v: Value =
        serde_json::from_str(&ok(&leep(cache.path(), root, &["--json", "files"]))).unwrap();
    assert_eq!(v["prefixes"], serde_json::json!(["sub"]));
    let out = ok(&leep(cache.path(), root, &["files", "--rev", "@"]));
    assert_eq!(lines(&out), ["sub/a.txt", "top.txt"]);
}

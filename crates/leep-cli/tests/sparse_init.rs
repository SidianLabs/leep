//! `leep init --prefix` through the real binary against the mock server: a
//! sparse checkout writes only files under the prefix, and `leep status`
//! reports nothing for the paths it left out.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;
use serde_json::Value;

fn leep(mock: &Mock, cache: &Path, dir: &Path, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .arg("--server")
        .arg(&mock.url)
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

/// Every file or symlink under `root`, relative and `/`-separated, skipping
/// the `.leep` metadata directory.
fn files_under(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap();
            if rel == Path::new(".leep") {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                stack.push(p);
            } else {
                let parts: Vec<_> = rel.iter().map(|s| s.to_string_lossy()).collect();
                out.push(parts.join("/"));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn init_with_prefix_writes_only_that_directory_and_status_is_clean() {
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("top.txt", "top\n", FileKind::Regular),
            ("sub/a.txt", "a\n", FileKind::Regular),
            ("sub/deep/b.txt", "b\n", FileKind::Regular),
            // Siblings that share the prefix's spelling but not its directory.
            ("subway.txt", "not sub\n", FileKind::Regular),
            ("sub2/c.txt", "not sub either\n", FileKind::Regular),
            ("other/d.txt", "d\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());

    ok(&leep(
        &mock,
        cache.path(),
        dir.path(),
        &["init", "--prefix", "sub"],
    ));

    assert_eq!(files_under(dir.path()), ["sub/a.txt", "sub/deep/b.txt"]);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sub/deep/b.txt")).unwrap(),
        "b\n"
    );
    for absent in ["other", "sub2"] {
        assert!(!dir.path().join(absent).exists(), "{absent} materialized");
    }

    let text = ok(&leep(&mock, cache.path(), dir.path(), &["status"]));
    assert!(
        text.contains("nothing to commit, working copy clean"),
        "status: {text}"
    );
    let json: Value = serde_json::from_str(&ok(&leep(
        &mock,
        cache.path(),
        dir.path(),
        &["--json", "status"],
    )))
    .unwrap();
    assert_eq!(json["changes"], Value::Array(vec![]), "status: {json}");
}

/// A path given where a revision goes is pointed at `--path` when the
/// target holds it, in a sparse copy for a path outside the prefixes too,
/// which is not on disk. It stays an error: the argument is never taken as
/// a path.
#[test]
fn a_path_outside_the_prefixes_given_as_a_revision_gets_the_path_hint() {
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("top.txt", "top\n", FileKind::Regular),
            ("sub/a.txt", "a\n", FileKind::Regular),
            ("other/d.txt", "d\n", FileKind::Regular),
            ("my docs/it's a.md", "m\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    ok(&leep(
        &mock,
        cache.path(),
        dir.path(),
        &["init", "--prefix", "sub"],
    ));
    assert!(!dir.path().join("other").exists());
    let sub = dir.path().join("sub");
    // Quoted for a shell where the path needs it, so the command pastes.
    let quoted = "'my docs/it'\\''s a.md'";
    let log_hint = format!("`leep log --path {quoted}` lists");
    let follow_hint = format!("(`--follow {quoted}` keeps");
    let provenance_hint = format!("`leep provenance --path {quoted}` counts");
    let cases: [(&Path, &[&str], Option<&str>); 9] = [
        (
            &sub,
            &["log", "../other/d.txt"],
            Some("`leep log --path other/d.txt` lists"),
        ),
        (dir.path(), &["log", "my docs/it's a.md"], Some(&log_hint)),
        (
            dir.path(),
            &["log", "my docs/it's a.md"],
            Some(&follow_hint),
        ),
        (
            dir.path(),
            &["provenance", "my docs/it's a.md"],
            Some(&provenance_hint),
        ),
        (
            dir.path(),
            &["log", "other/d.txt"],
            Some("`leep log --path other/d.txt` lists"),
        ),
        (
            &sub,
            &["log", "a.txt"],
            Some("`leep log --path sub/a.txt` lists"),
        ),
        (
            dir.path(),
            &["show", "other"],
            Some("`leep log --path other` lists"),
        ),
        (
            dir.path(),
            &["provenance", "top.txt"],
            Some("`leep provenance --path top.txt` counts"),
        ),
        (dir.path(), &["log", "nowhere.txt"], None),
    ];
    for (cwd, args, hint) in cases {
        let out = leep(&mock, cache.path(), cwd, args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(4), "{args:?}: {err}");
        match hint {
            Some(h) => assert!(
                err.contains("is a path here") && err.contains(h),
                "{args:?}: {err}"
            ),
            None => assert!(!err.contains("is a path here"), "{args:?}: {err}"),
        }
    }
}

/// A revision or ref name with a `.` or `..` part is not sent: the URL
/// parser would take it as a move to another path, so the answer would be
/// about another ref or ask for a login. It is a plain miss, exit 4.
#[test]
fn a_revision_with_a_dot_part_is_no_such_revision() {
    let mock = Mock::start();
    mock.seed(None, &[("top.txt", "top\n", FileKind::Regular)], &[]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    ok(&leep(&mock, cache.path(), dir.path(), &["init"]));
    mock.data.lock().unwrap().requests.clear();
    for args in [
        &["log", ".."][..],
        &["log", "a/../main"],
        &["show", "../main"],
        &["show", "."],
        &["diff", "main", "x/../main"],
    ] {
        let out = leep(&mock, cache.path(), dir.path(), args);
        let err = String::from_utf8_lossy(&out.stderr).to_lowercase();
        assert_eq!(out.status.code(), Some(4), "{args:?}: {err}");
        assert!(err.contains("no such revision"), "{args:?}: {err}");
        assert!(
            !err.contains("login") && !err.contains("authentication"),
            "{args:?}: {err}"
        );
    }
    // Nor does a switch land on the ref the parser would make of it.
    let out = leep(&mock, cache.path(), dir.path(), &["switch", "x/../main"]);
    assert_ne!(out.status.code(), Some(0));
    let sent = mock.data.lock().unwrap().requests.clone();
    // The mock sees a path after the parser moved it: `/v1/log/..` would
    // come as `/v1/`, `/v1/changesets/.` as `/v1/changesets/`.
    assert!(!sent.iter().any(|r| r.ends_with('/')), "{sent:?}");
    assert!(
        !sent.iter().any(|r| r.contains("/v1/refs/main")),
        "{sent:?}"
    );
}

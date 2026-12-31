//! Every `leep --json sync` answer says how many uncommitted changes it
//! `kept`, not only the one for a working copy already at the head.

mod common;

use std::path::Path;
use std::process::Command;

use common::Mock;
use leep_core::FileKind;

const R: FileKind = FileKind::Regular;

fn leep(home: &Path, dir: &Path, args: &[&str]) -> serde_json::Value {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    let out = c
        .current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("APPDATA", home.join("config"))
        .env("LEEP_CACHE_DIR", home.join("cache"))
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{args:?}: {stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(&stdout).unwrap_or(serde_json::Value::Null)
}

#[test]
fn every_sync_answer_says_what_it_kept() {
    let mock = Mock::start();
    let first = mock.seed(None, &[("a.txt", "one\n", R)], &[]);
    let home = tempfile::tempdir().unwrap();
    let (clean, edited) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for d in [&clean, &edited] {
        leep(home.path(), d.path(), &["--server", &mock.url, "init", "."]);
    }
    std::fs::write(edited.path().join("b.txt"), "mine\n").unwrap();
    std::fs::write(edited.path().join("a.txt"), "one, edited\n").unwrap();

    // Already at the head.
    let v = leep(home.path(), edited.path(), &["--json", "sync"]);
    assert_eq!(v["kept"], 2, "{v}");

    mock.seed(Some(first), &[("c.txt", "theirs\n", R)], &[]);
    // A clean working copy moved to the head.
    let v = leep(home.path(), clean.path(), &["--json", "sync"]);
    assert_eq!(v["kept"], 0, "{v}");
    // Uncommitted changes carried onto the head.
    let v = leep(home.path(), edited.path(), &["--json", "sync"]);
    assert_eq!(v["kept"], 2, "{v}");
    assert_eq!(
        std::fs::read_to_string(edited.path().join("a.txt")).unwrap(),
        "one, edited\n"
    );
}

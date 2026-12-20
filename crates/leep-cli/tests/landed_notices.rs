//! A `[landed]` notice about a changeset the working copy already holds
//! (its base, or an ancestor of it, as after a `sync` that took it) is not
//! printed: it would say "sync before you land" about work already here.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::api::Notice;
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

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

fn landed(id: ChangesetId, title: &str) -> Notice {
    serde_json::from_value(serde_json::json!({
        "level": "landed",
        "changeset": id,
        "landed_on": "main",
        "untrusted": { "title": title, "path": "src/a.rs", "other_path": "src/a.rs" },
    }))
    .unwrap()
}

#[test]
fn landed_notices_about_work_the_base_holds_are_not_printed() {
    let leep = Leep::new();
    let mock = Mock::start();
    let old = mock.seed(None, &[("src/a.rs", "a\n", FileKind::Regular)], &[]);
    let base = mock.seed(Some(old), &[("src/a.rs", "a1\n", FileKind::Regular)], &[]);
    let elsewhere = mock.seed_on(
        "other",
        Some(old),
        &[("src/a.rs", "a9\n", FileKind::Regular)],
        &[],
    );
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    mock.data.lock().unwrap().notices = vec![
        landed(base, "the base itself"),
        landed(old, "an ancestor of the base"),
        landed(elsewhere, "not here yet"),
    ];
    std::fs::write(wc.path().join("src/a.rs"), "a2\n").unwrap();
    let out = leep.run(wc.path(), &["status"]);
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("not here yet"), "{err}");
    assert!(!err.contains("the base itself"), "{err}");
    assert!(!err.contains("an ancestor of the base"), "{err}");

    // Dropped, not held: a later command does not print them either.
    mock.data.lock().unwrap().notices.clear();
    let out = leep.run(wc.path(), &["status"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("[landed]"), "{err}");
}

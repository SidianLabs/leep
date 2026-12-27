//! Branches are refs on the server. An agent used to git took `leep branch
//! -D X` then `leep switch -c X` for a local move and deleted a ref for
//! everyone, so creating and deleting one says, in a line of its own, that
//! it happened on the server, and a delete names the head it had and the
//! command that makes it again.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

fn leep(home: &Path, dir: &Path, url: &str, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("APPDATA", home.join("config"))
        .env("LEEP_CACHE_DIR", home.join("cache"))
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1")
        .args(["--server", url])
        .args(args)
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn creating_and_deleting_a_branch_say_it_is_on_the_server() {
    let mock = Mock::start();
    let head = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let home = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = leep(home.path(), wc.path(), &mock.url, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        (text(&out.stdout), text(&out.stderr))
    };
    run(&["init", "."]);

    let (out, err) = run(&["branch", "x"]);
    assert_eq!(
        out.trim(),
        format!("Created branch x at {}", &head.to_string()[..12])
    );
    assert_eq!(
        err.trim(),
        "x is a ref on the server, seen by everyone; `leep branch -d x` deletes it there"
    );

    let (out, err) = run(&["switch", "-c", "y"]);
    assert!(out.starts_with("Switched to branch y at "), "{out}");
    assert!(
        err.lines().any(|l| l
            == "Created branch y on the server, seen by everyone; `leep branch -d y` deletes it there"),
        "{err}"
    );
    // A plain switch creates nothing and says nothing of it.
    let (_, err) = run(&["switch", "x"]);
    assert!(!err.contains("on the server"), "{err}");

    let (out, err) = run(&["branch", "-D", "y"]);
    assert_eq!(
        out.trim(),
        format!("Deleted branch y (was {})", &head.to_string()[..12])
    );
    let again = format!("`leep branch y {head}`");
    assert_eq!(
        err.trim(),
        format!(
            "y is deleted on the server, for everyone; {again} makes it again at the head it had"
        )
    );
    // The command it names makes it again where it was.
    run(&["branch", "y", &head.to_string()]);
    let v: serde_json::Value = serde_json::from_str(&run(&["--json", "branch"]).0).unwrap();
    assert_eq!(v["refs"]["y"], head.to_string(), "{v}");

    // --json: one document on stdout, the switch adds `created`.
    let (out, _) = run(&["--json", "switch", "-c", "z"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["created"], true, "{v}");
    let (out, _) = run(&["--json", "switch", "x"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["created"], false, "{v}");
}

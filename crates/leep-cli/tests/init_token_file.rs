//! `leep init --token-file`: a worker given a token file (such as one
//! `leep agent spawn --token-file` wrote) keeps the token in the working
//! copy, so every later command authenticates without `LEEP_TOKEN`, even in
//! a harness that starts a new shell for each command (ADR 0112).

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::{Mock, Tokens};
use leep_core::FileKind;

const TOKENS: Tokens = Tokens {
    write: "w-token",
    read: "r-token",
};

fn leep(cache: &Path, dir: &Path, env_token: Option<&str>, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    if let Some(t) = env_token {
        c.env("LEEP_TOKEN", t);
    }
    c.current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn the_token_file_is_kept_privately_and_used_by_later_commands() {
    let mock = Mock::start_with_auth(TOKENS);
    mock.seed(None, &[("a.txt", "hi\n", FileKind::Regular)], &[]);
    let (tmp, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let tok = tmp.path().join("token");
    std::fs::write(&tok, format!("{}\n", TOKENS.write)).unwrap();
    let wc = tmp.path().join("wc");
    let tok_s = tok.to_str().unwrap();
    let wc_s = wc.to_str().unwrap();

    let out = leep(
        cache.path(),
        tmp.path(),
        None,
        &["--server", &mock.url, "init", "--token-file", tok_s, wc_s],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!text(&out.stdout).contains(TOKENS.write), "token printed");
    let config = std::fs::read_to_string(wc.join(".leep/config.json")).unwrap();
    assert!(config.contains(TOKENS.write), "{config}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(wc.join(".leep/config.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(m & 0o777, 0o600);
    }

    // A fresh shell, no LEEP_TOKEN: writes still authenticate.
    std::fs::write(wc.join("b.txt"), "new\n").unwrap();
    let out = leep(cache.path(), &wc, None, &["commit", "-m", "add b"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = leep(cache.path(), &wc, None, &["land"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
}

#[test]
fn a_bad_token_file_or_both_token_sources_are_refused() {
    let mock = Mock::start_with_auth(TOKENS);
    mock.seed(None, &[("a.txt", "hi\n", FileKind::Regular)], &[]);
    let (tmp, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let empty = tmp.path().join("empty");
    std::fs::write(&empty, "\n").unwrap();
    let wc = tmp.path().join("wc");
    let run = |args: &[&str]| {
        let mut full = vec!["--server", mock.url.as_str()];
        full.extend_from_slice(args);
        leep(cache.path(), tmp.path(), None, &full)
    };

    let out = run(&[
        "init",
        "--token-file",
        empty.to_str().unwrap(),
        wc.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("is empty"),
        "{}",
        text(&out.stderr)
    );
    assert!(!wc.join(".leep").exists());

    let missing = tmp.path().join("nope");
    let out = run(&[
        "init",
        "--token-file",
        missing.to_str().unwrap(),
        wc.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("cannot read token file"));

    let out = run(&[
        "--token",
        TOKENS.write,
        "init",
        "--token-file",
        empty.to_str().unwrap(),
        wc.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("not both"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn a_different_leep_token_in_the_environment_is_warned_about() {
    let mock = Mock::start_with_auth(TOKENS);
    mock.seed(None, &[("a.txt", "hi\n", FileKind::Regular)], &[]);
    let (tmp, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let tok = tmp.path().join("token");
    std::fs::write(&tok, TOKENS.write).unwrap();
    let wc = tmp.path().join("wc");
    let out = leep(
        cache.path(),
        tmp.path(),
        Some(TOKENS.read),
        &[
            "--server",
            &mock.url,
            "init",
            "--token-file",
            tok.to_str().unwrap(),
            wc.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("warning: LEEP_TOKEN is set to another token"),
        "{err}"
    );
    assert!(
        !err.contains(TOKENS.read) && !err.contains(TOKENS.write),
        "{err}"
    );
}

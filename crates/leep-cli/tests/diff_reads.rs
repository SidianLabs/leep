//! A diff downloads the content it prints as a checkout does: a blob that
//! fails once is tried again and the diff is printed, one that always
//! fails stops it with the file named and exit 3, and a server that is
//! away costs one wait for the whole diff, not one per file.

mod common;

use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use common::{Gateway, GatewayPage, Mock};
use leep_core::{FileKind, Hash};

const REG: FileKind = FileKind::Regular;

/// Runs `leep` with none of the caller's `LEEP_*` settings, with the
/// cache it is given: a fresh one makes a command download what it reads.
fn leep(dir: &Path, cache: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    leep_cmd(dir, cache, env, args).output().unwrap()
}

fn leep_cmd(dir: &Path, cache: &Path, env: &[(&str, &str)], args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .env("LEEP_AUTHOR", "tester")
        .env("LEEP_DEBUG_DOWNLOAD_BACKOFF_MS", "1")
        .env("NO_COLOR", "1")
        .envs(env.iter().copied())
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    c
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// `main` with a.txt and b.txt, `other` changing a.txt and adding n.txt,
/// and a working copy of `main` whose cache is `cache`, with a.txt edited.
fn setup(mock: &Mock, cache: &Path) -> tempfile::TempDir {
    let base = mock.seed(None, &[("a.txt", "a\n", REG), ("b.txt", "b\n", REG)], &[]);
    mock.seed_on(
        "other",
        Some(base),
        &[("a.txt", "a-other\n", REG), ("n.txt", "n-other\n", REG)],
        &[],
    );
    let wc = tempfile::tempdir().unwrap();
    let out = leep(wc.path(), cache, &[], &["--server", &mock.url, "init", "."]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    std::fs::write(wc.path().join("a.txt"), "edited\n").unwrap();
    wc
}

struct Case {
    what: &'static str,
    args: &'static [&'static str],
    blob: &'static str,
    /// What stdout holds once the command went through.
    shows: &'static str,
}

#[test]
fn a_diff_tries_its_downloads_again_and_names_the_file() {
    let cases = [
        Case {
            what: "diff of two revisions",
            args: &["diff", "main", "other"],
            blob: "a\n",
            shows: "+a-other",
        },
        Case {
            what: "show --stat",
            args: &["show", "--stat", "other"],
            blob: "a-other\n",
            shows: "a.txt | 2 +-",
        },
        Case {
            what: "show -p",
            args: &["show", "-p", "other"],
            blob: "a-other\n",
            shows: "+a-other",
        },
        Case {
            what: "diff of the working copy",
            args: &["diff"],
            blob: "a\n",
            shows: "+edited",
        },
    ];
    for c in cases {
        for flaky in [false, true] {
            let mock = Mock::start();
            let own = tempfile::tempdir().unwrap();
            let wc = setup(&mock, own.path());
            let h = Hash::of_blob(c.blob.as_bytes());
            {
                let mut d = mock.data.lock().unwrap();
                d.blob_gets.clear();
                match flaky {
                    true => d.flaky_blobs.insert(h, 1).is_none(),
                    false => d.fail_blobs.insert(h),
                };
            }
            let fresh = tempfile::tempdir().unwrap();
            let out = leep(wc.path(), fresh.path(), &[], c.args);
            let (stdout, err) = (text(&out.stdout), text(&out.stderr));
            let what = format!("{} ({})", c.what, if flaky { "once" } else { "always" });
            let tries = mock
                .data
                .lock()
                .unwrap()
                .blob_gets
                .iter()
                .filter(|g| **g == h)
                .count();
            if flaky {
                assert!(out.status.success(), "{what}: {err}");
                assert_eq!(tries, 2, "{what}: tried again");
                assert!(stdout.contains(c.shows), "{what}: {stdout}");
            } else {
                assert_eq!(out.status.code(), Some(3), "{what}: {err}");
                assert_eq!(tries, 4, "{what}: all its tries");
                assert!(
                    err.contains(&format!("(downloading blob {h}, the content of a.txt)")),
                    "{what}: {err}"
                );
                assert_eq!(stdout, "", "{what}: nothing printed");
            }
        }
    }
}

/// Twelve changed files and a server that is away: the downloads share
/// one outage clock, so the diff gives up once, not once per file.
#[test]
fn a_diff_of_many_files_waits_one_outage_in_all() {
    let mock = Mock::start();
    let names: Vec<String> = (0..12).map(|i| format!("f{i:02}.txt")).collect();
    let olds: Vec<String> = (0..12).map(|i| format!("old {i}\n")).collect();
    let news: Vec<String> = (0..12).map(|i| format!("new {i}\n")).collect();
    fn files<'a>(names: &'a [String], bodies: &'a [String]) -> Vec<(&'a str, &'a str, FileKind)> {
        names
            .iter()
            .zip(bodies)
            .map(|(n, b)| (n.as_str(), b.as_str(), REG))
            .collect()
    }
    let base = mock.seed(None, &files(&names, &olds), &[]);
    mock.seed_on("other", Some(base), &files(&names, &news), &[]);
    let own = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let out = leep(
        wc.path(),
        own.path(),
        &[],
        &["--server", &mock.url, "init", "."],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    mock.data.lock().unwrap().gateway = Some(Gateway::BlobsPage(GatewayPage::json(
        502,
        r#"{"message":"Bad Gateway"}"#,
    )));
    let limit = Duration::from_millis(1500);
    let started = Instant::now();
    let fresh = tempfile::tempdir().unwrap();
    let out = leep(
        wc.path(),
        fresh.path(),
        // One at a time: twelve clocks would then wait one after another.
        &[
            ("LEEP_DEBUG_OUTAGE_MS", "1500"),
            ("LEEP_DOWNLOAD_JOBS", "1"),
        ],
        &["diff", "main", "other"],
    );
    let took = started.elapsed();
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert_eq!(
        err.matches("the server did not answer for").count(),
        1,
        "{err}"
    );
    assert!(took >= limit, "it waited the outage out: {took:?}");
    // A wait per file would take twelve limits; a loaded runner may be slow.
    assert!(took < limit * 12, "one wait, not one per file: {took:?}");
}

/// A diff of the working copy reads the disk and the state under the
/// working copy's lock and gives it up before it downloads: while it waits
/// out an outage, a command that writes there goes ahead at once.
#[test]
fn a_working_copy_diff_waits_out_an_outage_without_the_lock() {
    let mock = Mock::start();
    let own = tempfile::tempdir().unwrap();
    let wc = setup(&mock, own.path());
    mock.data.lock().unwrap().gateway = Some(Gateway::BlobsPage(GatewayPage::json(
        502,
        r#"{"message":"Bad Gateway"}"#,
    )));
    let fresh = tempfile::tempdir().unwrap();
    // Long enough that the diff still waits when the command below runs,
    // however slow the runner.
    let mut diff = leep_cmd(
        wc.path(),
        fresh.path(),
        &[("LEEP_DEBUG_OUTAGE_MS", "15000")],
        &["diff"],
    )
    .spawn()
    .unwrap();
    // Once a blob read has been answered by the gateway the diff is in its
    // download, waiting out the outage.
    let started = Instant::now();
    while mock.data.lock().unwrap().gateway_blob_pages == 0 {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the diff never asked for a blob"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = leep(
        wc.path(),
        own.path(),
        &[("LEEP_LOCK_WAIT", "0")],
        &["config", "author", "Other <o@example.com>"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        diff.try_wait().unwrap().is_none(),
        "the diff was not waiting"
    );
    let d = diff.wait_with_output().unwrap();
    let err = text(&d.stderr);
    assert_eq!(d.status.code(), Some(3), "{err}");
    assert!(err.contains("the server did not answer for 15s"), "{err}");
}

/// A cache folder nothing can be written in: its parent is a file, which
/// holds on every system and for every user.
fn unwritable(dir: &Path) -> std::path::PathBuf {
    std::fs::write(dir.join("file"), "").unwrap();
    dir.join("file").join("cache")
}

/// A command that only reads has its answer when the content arrived: a
/// cache it cannot write is said once, and the output is the same.
#[test]
fn a_read_goes_on_without_a_cache_it_cannot_write() {
    let mock = Mock::start();
    let own = tempfile::tempdir().unwrap();
    let wc = setup(&mock, own.path());
    let tmp = tempfile::tempdir().unwrap();
    let bad = unwritable(tmp.path());
    for (args, shows) in [
        (&["diff", "main", "other"][..], "+a-other"),
        (&["show", "-p", "other"], "+n-other"),
        (&["show", "--stat", "other"], "a.txt | 2 +-"),
        (&["diff"], "+edited"),
    ] {
        let good = tempfile::tempdir().unwrap();
        let want = leep(wc.path(), good.path(), &[], args);
        assert!(want.status.success(), "{args:?}: {}", text(&want.stderr));
        assert!(!text(&want.stderr).contains("cannot be written"));
        assert!(text(&want.stdout).contains(shows), "{args:?}");

        let got = leep(wc.path(), &bad, &[], args);
        let err = text(&got.stderr);
        assert!(got.status.success(), "{args:?}: {err}");
        assert_eq!(text(&got.stdout), text(&want.stdout), "{args:?}");
        assert_eq!(
            err.matches("cannot be written").count(),
            1,
            "{args:?}: {err}"
        );
    }
}

/// The content is checked all the same: wrong bytes are refused, not shown.
#[test]
fn wrong_content_is_refused_without_a_cache_too() {
    let mock = Mock::start();
    let own = tempfile::tempdir().unwrap();
    let wc = setup(&mock, own.path());
    let tmp = tempfile::tempdir().unwrap();
    let bad = unwritable(tmp.path());
    let h = Hash::of_blob(b"a-other\n");
    mock.data
        .lock()
        .unwrap()
        .blobs
        .insert(h, b"a-wrong\n".to_vec());
    let got = leep(wc.path(), &bad, &[], &["diff", "main", "other"]);
    assert!(!got.status.success());
    assert!(
        !text(&got.stdout).contains("a-wrong"),
        "{}",
        text(&got.stdout)
    );
    let err = text(&got.stderr);
    assert!(err.contains("does not match hash"), "{err}");
}

/// Status compares an edited file with the deleted one it came from, which
/// takes a read too.
#[test]
fn status_finds_a_rename_without_a_cache_it_cannot_write() {
    let mock = Mock::start();
    let body: String = (0..40).map(|i| format!("line {i}\n")).collect();
    mock.seed(None, &[("old.txt", &body, REG)], &[]);
    let own = tempfile::tempdir().unwrap();
    let wc = tempfile::tempdir().unwrap();
    let init = ["--server", &mock.url, "init", "."];
    let out = leep(wc.path(), own.path(), &[], &init);
    assert!(out.status.success(), "{}", text(&out.stderr));
    std::fs::remove_file(wc.path().join("old.txt")).unwrap();
    std::fs::write(wc.path().join("new.txt"), format!("{body}more\n")).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let empty = tempfile::tempdir().unwrap();
    let full = [("LEEP_DEBUG_CACHE_FULL", "1")];
    for (cache, env) in [
        (unwritable(tmp.path()), &[][..]),
        (empty.path().to_path_buf(), &full[..]),
    ] {
        let got = leep(wc.path(), &cache, env, &["status"]);
        let (shown, err) = (text(&got.stdout), text(&got.stderr));
        assert!(got.status.success(), "{err}");
        assert!(
            shown.contains("old.txt") && shown.contains("->"),
            "{shown}\n{err}"
        );
        assert_eq!(err.matches("cannot be written").count(), 1, "{err}");
    }
}

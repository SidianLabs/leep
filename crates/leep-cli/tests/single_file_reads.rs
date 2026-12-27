//! Commands that read one file at a time (restore, resolve, the put-back
//! of an abort) download it as a checkout does: a blob that fails once is
//! tried again and the command goes through, and one that always fails
//! stops it with the file named, exit 3, and nothing in the working copy
//! changed.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::{FileKind, Hash};

const REG: FileKind = FileKind::Regular;

/// Runs `leep` with none of the caller's `LEEP_*` settings, with the
/// cache it is given: a fresh one makes a command download what it reads.
fn leep(dir: &Path, cache: &Path, args: &[&str]) -> Output {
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
        .args(args)
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn read(dir: &Path, p: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(p)).ok()
}

/// `main` with a.txt and b.txt, `other` changing a.txt and adding n.txt,
/// and a working copy of `main` whose cache is `cache`.
fn setup(mock: &Mock, cache: &Path) -> tempfile::TempDir {
    let base = mock.seed(None, &[("a.txt", "a\n", REG), ("b.txt", "b\n", REG)], &[]);
    mock.seed_on(
        "other",
        Some(base),
        &[("a.txt", "a-other\n", REG), ("n.txt", "n-other\n", REG)],
        &[],
    );
    let wc = tempfile::tempdir().unwrap();
    let out = leep(wc.path(), cache, &["--server", &mock.url, "init", "."]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    wc
}

/// What one command does with `blob` failing: always (`flaky` false) or
/// once (`flaky` true), from a cache that lacks it.
struct Case {
    what: &'static str,
    /// Run before, with the working copy's own cache.
    prepare: fn(&Path, &Path),
    args: &'static [&'static str],
    blob: &'static str,
    /// The file that is named, and must be as it was on a failure.
    path: &'static str,
    /// What `path` holds once the command went through.
    after: Option<&'static str>,
}

fn edit_a(wc: &Path, _: &Path) {
    std::fs::write(wc.join("a.txt"), "edited\n").unwrap();
}

fn nothing(_: &Path, _: &Path) {}

fn conflict(wc: &Path, cache: &Path) {
    std::fs::write(wc.join("a.txt"), "mine\n").unwrap();
    let out = leep(wc, cache, &["commit", "-m", "mine"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = leep(wc, cache, &["merge", "other"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            what: "restore a path",
            prepare: edit_a,
            args: &["restore", "--force", "a.txt"],
            blob: "a\n",
            path: "a.txt",
            after: Some("a\n"),
        },
        Case {
            what: "restore --source",
            prepare: nothing,
            args: &["restore", "--source", "other", "n.txt"],
            blob: "n-other\n",
            path: "n.txt",
            after: Some("n-other\n"),
        },
        Case {
            what: "resolve --theirs",
            prepare: conflict,
            args: &["resolve", "--theirs", "a.txt"],
            blob: "a-other\n",
            path: "a.txt",
            after: Some("a-other\n"),
        },
        Case {
            what: "merge --abort",
            prepare: conflict,
            args: &["merge", "--abort"],
            blob: "mine\n",
            path: "a.txt",
            after: Some("mine\n"),
        },
    ]
}

#[test]
fn a_single_file_read_is_tried_again_and_names_its_file() {
    for c in cases() {
        for flaky in [false, true] {
            let mock = Mock::start();
            let own = tempfile::tempdir().unwrap();
            let wc = setup(&mock, own.path());
            (c.prepare)(wc.path(), own.path());
            let before = read(wc.path(), c.path);
            let h = Hash::of_blob(c.blob.as_bytes());
            {
                let mut d = mock.data.lock().unwrap();
                match flaky {
                    true => {
                        d.flaky_blobs.insert(h, 1);
                    }
                    false => {
                        d.fail_blobs.insert(h);
                    }
                }
            }
            let fresh = tempfile::tempdir().unwrap();
            let out = leep(wc.path(), fresh.path(), c.args);
            let err = text(&out.stderr);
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
                assert!(tries >= 2, "{what}: tried again");
                assert_eq!(read(wc.path(), c.path).as_deref(), c.after, "{what}");
            } else {
                assert_eq!(out.status.code(), Some(3), "{what}: {err}");
                // Four tries; a look that only compares may ask once more.
                assert!(tries >= 4, "{what}: all its tries, not {tries}");
                assert!(
                    err.contains(&format!(
                        "(downloading blob {h}, the content of {})",
                        c.path
                    )),
                    "{what}: {err}"
                );
                assert_eq!(read(wc.path(), c.path), before, "{what}: nothing written");
            }
        }
    }
}

/// A stack B on A, where main squashed A and then changed the same line as
/// B: a restack of B stops on the conflict, and its `--abort` first puts
/// f.txt back as the stopped restack's base has it (main's "m"), reading
/// that blob as a checkout does, then checks out B again.
#[test]
fn a_restack_abort_reads_what_it_puts_back_as_a_checkout_does() {
    for flaky in [false, true] {
        let mock = Mock::start();
        mock.data.lock().unwrap().land_ids = true;
        let o = mock.seed_as("main", "O", None, &[("f.txt", "o\n", REG)], &[]);
        let a = mock.seed_as("review/a", "A1", Some(o), &[("f.txt", "a\n", REG)], &[]);
        let s = mock.seed_as("main", "A", Some(o), &[("f.txt", "a\n", REG)], &[]);
        mock.seed_as("main", "M", Some(s), &[("f.txt", "m\n", REG)], &[]);
        mock.seed_as("review/b", "B1", Some(a), &[("f.txt", "b\n", REG)], &[]);
        let own = tempfile::tempdir().unwrap();
        let wc = tempfile::tempdir().unwrap();
        let w = wc.path();
        let url = mock.url.as_str();
        let out = leep(
            w,
            own.path(),
            &["--server", url, "init", "--ref", "review/b", "."],
        );
        assert!(out.status.success(), "{}", text(&out.stderr));
        let out = leep(w, own.path(), &["restack"]);
        assert_eq!(
            out.status.code(),
            Some(5),
            "{}{}",
            text(&out.stdout),
            text(&out.stderr)
        );
        let before = read(w, "f.txt");
        let h = Hash::of_blob(b"m\n");
        {
            let mut d = mock.data.lock().unwrap();
            match flaky {
                true => {
                    d.flaky_blobs.insert(h, 1);
                }
                false => {
                    d.fail_blobs.insert(h);
                }
            }
        }
        let fresh = tempfile::tempdir().unwrap();
        let out = leep(w, fresh.path(), &["restack", "--abort"]);
        let err = text(&out.stderr);
        if flaky {
            assert!(out.status.success(), "{err}");
            assert_eq!(read(w, "f.txt").as_deref(), Some("b\n"));
        } else {
            assert_eq!(out.status.code(), Some(3), "{err}");
            assert!(
                err.contains(&format!("(downloading blob {h}, the content of f.txt)")),
                "{err}"
            );
            assert_eq!(read(w, "f.txt"), before, "nothing written");
        }
    }
}

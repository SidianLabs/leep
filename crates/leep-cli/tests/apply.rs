//! `leep apply`: patches from `leep diff --binary` and from git, taken into
//! a working copy, against the mock server.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

const BIN_OLD: &str = "\0\u{1}\u{2}binary\0old";
const BIN_NEW: &str = "\0\u{1}\u{2}binary\0new and longer";

fn seeded() -> Mock {
    let mock = Mock::start();
    let reg = FileKind::Regular;
    mock.seed(
        None,
        &[
            ("a.txt", "one\ntwo\nthree\nfour\nfive\nsix\nseven\n", reg),
            ("b.txt", "to be deleted\n", reg),
            ("c.txt", "moved\nwith\nthese\nlines\n", reg),
            ("img.bin", BIN_OLD, reg),
            ("run.sh", "echo hi\n", reg),
            ("src/keep.rs", "fn main() {}\n", reg),
        ],
        &[],
    );
    mock
}

struct Wc<'a> {
    mock: &'a Mock,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl<'a> Wc<'a> {
    fn new(mock: &'a Mock) -> Wc<'a> {
        let wc = Wc {
            mock,
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
        };
        ok(&wc.run(&["init"]));
        wc
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.dir.path())
            .env("LEEP_CACHE_DIR", self.cache.path())
            .arg("--server")
            .arg(&self.mock.url)
            .args(args);
        c
    }

    /// `leep apply` of `text`, with `extra` arguments before the file.
    fn apply(&self, text: &str, extra: &[&str]) -> Output {
        let f = tempfile::NamedTempFile::new().unwrap();
        fs::write(f.path(), text).unwrap();
        let mut args = vec!["apply"];
        args.extend(extra);
        args.push(f.path().to_str().unwrap());
        self.run(&args)
    }

    fn path(&self, p: &str) -> std::path::PathBuf {
        self.dir.path().join(p)
    }

    fn write(&self, p: &str, body: &[u8]) {
        let abs = self.path(p);
        fs::create_dir_all(abs.parent().unwrap()).unwrap();
        fs::write(abs, body).unwrap();
    }

    /// Every file but `.leep`, with its content and whether it is executable.
    fn tree(&self) -> BTreeMap<String, (Vec<u8>, bool)> {
        let mut out = BTreeMap::new();
        walk(self.dir.path(), self.dir.path(), &mut out);
        out
    }

    fn patch_file(&self, args: &[&str]) -> tempfile::NamedTempFile {
        let out = self.run(args);
        let text = ok(&out);
        let f = tempfile::NamedTempFile::new().unwrap();
        fs::write(f.path(), text).unwrap();
        f
    }
}

fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, (Vec<u8>, bool)>) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let rel = p
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel == ".leep" || rel == ".git" {
            continue;
        }
        if fs::symlink_metadata(&p).unwrap().file_type().is_symlink() {
            let target = fs::read_link(&p).unwrap();
            out.insert(rel, (target.to_string_lossy().as_bytes().to_vec(), false));
        } else if p.is_dir() {
            walk(root, &p, out);
        } else {
            out.insert(rel, (fs::read(&p).unwrap(), executable(&p)));
        }
    }
}

#[cfg(unix)]
fn executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).unwrap().permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_: &Path) -> bool {
    false
}

#[cfg(unix)]
fn chmod_x(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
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

/// Every kind of change in one working copy.
fn change_everything(a: &Wc) {
    a.write("a.txt", b"one\ntwo\nTHREE\nfour\nfive\nsix\nseven\neight\n");
    fs::remove_file(a.path("b.txt")).unwrap();
    fs::rename(a.path("c.txt"), a.path("d.txt")).unwrap();
    a.write("e/new.txt", b"brand new\n");
    a.write("img.bin", BIN_NEW.as_bytes());
    a.write("new.bin", b"\0\0\x7fnew binary");
    #[cfg(unix)]
    chmod_x(&a.path("run.sh"));
}

#[test]
fn a_binary_diff_carries_every_change_to_another_working_copy() {
    let mock = seeded();
    let a = Wc::new(&mock);
    let b = Wc::new(&mock);
    change_everything(&a);
    let patch = a.patch_file(&["diff", "--binary"]);
    let text = fs::read_to_string(patch.path()).unwrap();
    assert!(
        text.contains("rename from c.txt\nrename to d.txt\n"),
        "{text}"
    );
    assert!(text.contains("GIT binary patch"), "{text}");

    // --check writes nothing.
    let before = b.tree();
    let said = ok(&b.run(&["apply", "--check", patch.path().to_str().unwrap()]));
    assert!(said.starts_with("Would apply"), "{said}");
    assert_eq!(b.tree(), before);

    let said = ok(&b.run(&["apply", patch.path().to_str().unwrap()]));
    assert!(said.contains("R c.txt -> d.txt"), "{said}");
    assert_eq!(b.tree(), a.tree());
    // Status agrees: the same changes, nothing conflicted.
    let st = |w: &Wc| ok(&w.run(&["status"]));
    assert_eq!(st(&b), st(&a));

    // Applying again finds the new files in place and the old ones gone.
    let again = b.run(&["apply", patch.path().to_str().unwrap()]);
    assert_eq!(again.status.code(), Some(1), "{again:?}");
    assert_eq!(b.tree(), a.tree());
}

#[test]
fn a_plain_diff_of_a_binary_file_is_refused_with_the_flag_to_use() {
    let mock = seeded();
    let a = Wc::new(&mock);
    let b = Wc::new(&mock);
    a.write("img.bin", BIN_NEW.as_bytes());
    a.write("a.txt", b"changed\n");
    let patch = a.patch_file(&["diff"]);
    let before = b.tree();
    let out = b.run(&["apply", patch.path().to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--binary") && err.contains("img.bin"), "{err}");
    // Nothing applied, a.txt included.
    assert_eq!(b.tree(), before);
}

#[test]
fn a_hunk_that_does_not_fit_leaves_markers_and_blocks_the_commit() {
    let mock = seeded();
    let a = Wc::new(&mock);
    let b = Wc::new(&mock);
    a.write("a.txt", b"one\ntwo\nTHREE\nfour\nfive\nsix\nSEVEN\n");
    let patch = a.patch_file(&["diff"]);
    // b moved everything down two lines and changed a line the hunk needs
    // (both edits fall in one hunk at three lines of context).
    b.write("a.txt", b"x\ny\none\ntwo\nthree\nfour\nfive\nsix\nseven!\n");
    let out = b.run(&["--json", "apply", patch.path().to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["conflicts"], serde_json::json!(["a.txt"]));
    // Its own list of paths left as they were, and the working copy's count.
    assert_eq!(v["unresolved"], serde_json::json!([]), "{v}");
    assert_eq!(v["conflicted_count"], 1, "{v}");
    let text = fs::read_to_string(b.path("a.txt")).unwrap();
    assert!(
        text.starts_with("x\ny\n<<<<<<< working copy\none\ntwo\nthree\n"),
        "{text}"
    );
    assert!(text.contains("||||||| patch (before)\n"), "{text}");
    assert!(text.contains(">>>>>>> patch (after)\n"), "{text}");
    let st = ok(&b.run(&["status"]));
    assert!(st.contains("a.txt"), "{st}");
    let commit = b.run(&["commit", "-m", "x"]);
    assert!(!commit.status.success(), "{commit:?}");
}

#[test]
fn a_missing_file_applies_nothing() {
    let mock = seeded();
    let a = Wc::new(&mock);
    let b = Wc::new(&mock);
    a.write("a.txt", b"changed\n");
    a.write("b.txt", b"changed too\n");
    let patch = a.patch_file(&["diff"]);
    fs::remove_file(b.path("b.txt")).unwrap();
    let before = b.tree();
    let out = b.run(&["apply", patch.path().to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("nothing applied") && err.contains("b.txt"),
        "{err}"
    );
    assert_eq!(b.tree(), before);
}

/// A patch git makes, with its binary deltas, applies as git applies it.
#[test]
fn a_git_patch_applies() {
    let git = |dir: &Path, args: &[&str]| {
        Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
            .args(["-c", "core.autocrlf=false"])
            .args(args)
            .output()
    };
    let Ok(v) = git(Path::new("."), &["--version"]) else {
        eprintln!("git not found: skipped");
        return;
    };
    if !v.status.success() {
        return;
    }
    let mock = seeded();
    let b = Wc::new(&mock);
    let repo = tempfile::tempdir().unwrap();
    // The same base as the mock's main, committed in git.
    for (p, (body, _)) in b.tree() {
        let abs = repo.path().join(&p);
        fs::create_dir_all(abs.parent().unwrap()).unwrap();
        fs::write(abs, body).unwrap();
    }
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &["commit", "-qm", "base"],
    ] {
        assert!(git(repo.path(), args).unwrap().status.success());
    }
    // A large binary changed a little, so git writes a delta.
    let big: Vec<u8> = (0..20_000u32).flat_map(|i| i.to_le_bytes()).collect();
    fs::write(repo.path().join("img.bin"), &big).unwrap();
    for args in [&["add", "-A"][..], &["commit", "-qm", "big"]] {
        assert!(git(repo.path(), args).unwrap().status.success());
    }
    b.write("img.bin", &big);
    let mut changed = big.clone();
    changed[40_000] ^= 0xff;
    fs::write(repo.path().join("img.bin"), &changed).unwrap();
    fs::write(
        repo.path().join("a.txt"),
        "one\ntwo\nthree\n4\nfive\nsix\nseven\n",
    )
    .unwrap();
    fs::rename(repo.path().join("c.txt"), repo.path().join("moved.txt")).unwrap();
    fs::remove_file(repo.path().join("b.txt")).unwrap();
    fs::write(repo.path().join("n.txt"), "new\n").unwrap();
    assert!(git(repo.path(), &["add", "-A"]).unwrap().status.success());
    let out = git(repo.path(), &["diff", "--cached", "--binary", "-M"]).unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("GIT binary patch"), "{text}");
    let patch = tempfile::NamedTempFile::new().unwrap();
    fs::write(patch.path(), &text).unwrap();

    ok(&b.run(&["apply", patch.path().to_str().unwrap()]));
    let mut want = BTreeMap::new();
    walk(repo.path(), repo.path(), &mut want);
    let strip = |t: BTreeMap<String, (Vec<u8>, bool)>| -> BTreeMap<String, Vec<u8>> {
        t.into_iter().map(|(p, (b, _))| (p, b)).collect()
    };
    assert_eq!(strip(b.tree()), strip(want));
}

fn refused(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A new file `path` holding `x`.
fn adds(path: &str) -> String {
    format!("--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+x\n")
}

#[test]
fn paths_out_of_the_checkout_or_into_its_metadata_are_refused() {
    let mock = seeded();
    let b = Wc::new(&mock);
    let before = b.tree();
    let state = fs::read(b.path(".leep/state.json")).unwrap();
    for path in [
        "../outside",
        "src/../../outside",
        "/tmp/outside",
        ".leep/state.json",
        ".leep/x",
        ".git/config",
        "src/.git/hooks/pre-commit",
    ] {
        let err = refused(&b.apply(&adds(path), &[]));
        assert!(!err.contains("panicked"), "{err}");
        // As the old side of a change and of a rename, too.
        let change = format!("--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-a\n+b\n");
        refused(&b.apply(&change, &[]));
        refused(&b.apply(&format!("renamed: a.txt -> {path} (100%)\n"), &[]));
        refused(&b.apply(&format!("renamed: {path} -> z.txt (100%)\n"), &[]));
    }
    assert_eq!(b.tree(), before);
    assert_eq!(fs::read(b.path(".leep/state.json")).unwrap(), state);
    assert!(!b.dir.path().parent().unwrap().join("outside").exists());
}

/// Runs `leep apply` and fails the test, rather than hanging it, when it
/// does not finish.
#[cfg(unix)]
fn apply_within(b: &Wc, text: &str, secs: u64) -> Output {
    let f = tempfile::NamedTempFile::new().unwrap();
    fs::write(f.path(), text).unwrap();
    let mut child = b
        .cmd(&["apply", f.path().to_str().unwrap()])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed().as_secs() > secs {
            child.kill().unwrap();
            panic!("leep apply did not finish in {secs}s");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

#[cfg(unix)]
#[test]
fn nothing_is_read_or_written_through_a_symlinked_directory() {
    let mock = seeded();
    let b = Wc::new(&mock);
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret"), "s\n").unwrap();
    std::os::unix::fs::symlink(outside.path(), b.path("link")).unwrap();
    std::os::unix::fs::symlink("/dev", b.path("dev")).unwrap();
    let before = b.tree();
    for text in [
        "--- a/link/secret\n+++ b/link/secret\n@@ -1 +1 @@\n-s\n+t\n".to_string(),
        "--- a/link/secret\n+++ /dev/null\n@@ -1 +0,0 @@\n-s\n".to_string(),
        adds("link/secret"),
        adds("link/new"),
        "renamed: a.txt -> link/new (100%)\n".to_string(),
        // Reading these would block or never end.
        "--- a/dev/zero\n+++ b/dev/zero\n@@ -1 +1 @@\n-a\n+b\n".to_string(),
        "--- a/dev/stdin\n+++ b/dev/stdin\n@@ -1 +1 @@\n-a\n+b\n".to_string(),
    ] {
        let err = refused(&apply_within(&b, &text, 20));
        assert!(err.contains("is a symbolic link"), "{text}: {err}");
        // Nothing about what is behind the link comes back.
        assert!(
            !err.contains("already exists") && !err.contains("differs"),
            "{err}"
        );
    }
    assert_eq!(b.tree(), before);
    let names: Vec<_> = fs::read_dir(outside.path()).unwrap().collect();
    assert_eq!(names.len(), 1);
    assert_eq!(fs::read(outside.path().join("secret")).unwrap(), b"s\n");
}

#[cfg(unix)]
#[test]
fn a_symlink_the_patch_makes_is_not_written_through() {
    let mock = seeded();
    let b = Wc::new(&mock);
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().to_str().unwrap();
    let link = format!(
        "diff --git a/link b/link\nnew file mode 120000\n--- /dev/null\n+++ b/link\n\
@@ -0,0 +1 @@\n+{target}\n\\ No newline at end of file\n"
    );
    let before = b.tree();
    for text in [
        format!("{link}{}", adds("link/x")),
        format!("{}{link}", adds("link/x")),
    ] {
        let err = refused(&b.apply(&text, &[]));
        assert!(
            err.contains("link is a symbolic link, not a directory"),
            "{err}"
        );
    }
    assert_eq!(b.tree(), before);
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn a_fifo_in_the_working_copy_is_refused_not_read() {
    let mock = seeded();
    let b = Wc::new(&mock);
    let made = Command::new("mkfifo").arg(b.path("pipe")).status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("skipped: no mkfifo");
        return;
    }
    let text = "--- a/pipe\n+++ b/pipe\n@@ -1 +1 @@\n-a\n+b\n";
    let err = refused(&apply_within(&b, text, 20));
    assert!(err.contains("not a regular file"), "{err}");
}

#[test]
fn a_path_in_two_blocks_is_refused() {
    let mock = seeded();
    let a = Wc::new(&mock);
    let b = Wc::new(&mock);
    a.write("a.txt", b"ONE\ntwo\nthree\nfour\nfive\nsix\nseven\n");
    let first = ok(&a.run(&["diff"]));
    // A second patch made on top of the first, as `cat p1 p2` joins them.
    let second = "--- a/a.txt\n+++ b/a.txt\n@@ -7 +7 @@\n-seven\n+SEVEN\n";
    let before = b.tree();
    let err = refused(&b.apply(&format!("{first}{second}"), &[]));
    assert!(err.contains("a.txt is in 2 file blocks"), "{err}");
    assert_eq!(b.tree(), before);
    // A rename onto a path another block changes, too.
    let text = format!(
        "renamed: c.txt -> a.txt (80%)\n--- a/c.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-moved\n+Moved\n{}",
        "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+1\n"
    );
    let err = refused(&b.apply(&text, &[]));
    assert!(err.contains("2 file blocks"), "{err}");
    // And a `---`/`+++` pair naming other paths than its `renamed:` line,
    // when the rename changes content and so needs its hunk.
    let text = "renamed: c.txt -> d.txt (80%)\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+1\n";
    let err = refused(&b.apply(text, &[]));
    assert!(err.contains("other paths"), "{err}");
    assert_eq!(b.tree(), before);
    // A pure rename has no hunk: as `leep diff` writes it, the next file's
    // `---` starts its own block.
    let text = "renamed: c.txt -> d.txt (100%)\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+1\n";
    ok(&b.apply(text, &[]));
    assert_eq!(b.tree()["d.txt"].0, before["c.txt"].0);
    assert!(b.tree()["a.txt"].0.starts_with(b"1\n"));
}

#[test]
fn damaged_patches_are_errors_not_panics() {
    let mock = seeded();
    let b = Wc::new(&mock);
    for text in [
        "Binary files differ\n",
        "--- \"a/\\1x\u{20ac}\"\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+1\n",
        "--- a/a.txt\n+++ b/a.txt\n@@ -9223372036854775808,1 +1 @@\n-one\n+1\n",
        "--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-one\n+1\n-two\n+2\n",
        "diff --git a/m b/m\nnew file mode 160000\n--- /dev/null\n+++ b/m\n@@ -0,0 +1 @@\n+Subproject commit 0\n",
    ] {
        let out = b.apply(text, &[]);
        assert_eq!(out.status.code(), Some(1), "{text}: {out:?}");
    }
}

#[test]
fn binary_content_past_the_limit_is_refused() {
    let mock = seeded();
    let b = Wc::new(&mock);
    let data = vec![7u8; 3 << 20];
    let text = format!(
        "diff --git a/big.bin b/big.bin\nnew file mode 100644\nGIT binary patch\n{}{}",
        leep_cli::patch::literal_block(&data),
        leep_cli::patch::literal_block(b"")
    );
    let err = refused(&b.apply(&text, &["--max-binary-mib", "2"]));
    assert!(err.contains("--max-binary-mib"), "{err}");
    assert!(!b.path("big.bin").exists());
    ok(&b.apply(&text, &["--max-binary-mib", "3"]));
    assert_eq!(fs::read(b.path("big.bin")).unwrap(), data);
}

/// Runs `args` in `b` and kills it once `path` holds conflict markers.
/// Whether the kill landed while it was still running (in the window
/// between the first marker and the final save).
#[cfg(unix)]
fn kill_after_markers(b: &Wc, args: &[&str], path: &str) -> bool {
    let mut child = b
        .cmd(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    loop {
        if fs::read_to_string(b.path(path)).is_ok_and(|t| t.contains("<<<<<<<")) {
            let _ = child.kill();
            return child.wait().unwrap().code().is_none();
        }
        if child.try_wait().unwrap().is_some() {
            return false;
        }
        assert!(start.elapsed().as_secs() < 60, "{args:?} did not finish");
        std::thread::sleep(std::time::Duration::from_micros(200));
    }
}

/// The base a refusal after a kill tells to check out again.
fn base_named(err: &str) -> String {
    let (_, rest) = err
        .split_once("checkout --force ")
        .unwrap_or_else(|| panic!("no checkout named: {err}"));
    rest.chars().take_while(char::is_ascii_hexdigit).collect()
}

/// Many files after `a.txt`, so a kill can land between writing it and the
/// final save.
fn many_files() -> Vec<(String, String)> {
    (0..3000)
        .map(|i| (format!("z/f{i:04}.txt"), format!("{i}\n").repeat(50)))
        .collect()
}

/// Killed while writing, `leep apply` leaves the working copy refusing
/// status and commit, naming the files, until a checkout puts them back.
#[cfg(unix)]
#[test]
fn a_kill_while_writing_leaves_commands_refusing_until_a_checkout() {
    let mock = seeded();
    let a = Wc::new(&mock);
    let b = Wc::new(&mock);
    a.write("a.txt", b"one\ntwo\nTHREE\nfour\nfive\nsix\nseven\n");
    for (p, body) in many_files() {
        a.write(&p, body.as_bytes());
    }
    let f = a.patch_file(&["diff"]);
    // a.txt does not fit, and is written first: the files after it are
    // the window.
    let edited = b"one\ntwo\n3\nfour\nfive\nsix\nseven\n";
    let mut tries = 0;
    loop {
        tries += 1;
        assert!(tries <= 20, "the kill never landed inside the window");
        b.write("a.txt", edited);
        if kill_after_markers(&b, &["apply", f.path().to_str().unwrap()], "a.txt") {
            break;
        }
        // It finished first: its conflicts are on record.
        let commit = b.run(&["commit", "-m", "with markers"]);
        assert!(
            text(&commit.stderr).contains("unresolved conflicts in a.txt"),
            "{commit:?}"
        );
        ok(&b.run(&["checkout", "--force", "main"]));
        fs::remove_dir_all(b.path("z")).unwrap();
    }
    let out = b.run(&["commit", "-m", "x"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        text(&out.stderr).contains("cut off while writing a.txt"),
        "{out:?}"
    );
    // Status lists the changes, with the refusal as a note above them.
    let err = ok(&b.run(&["status"]));
    assert!(err.contains("note: a command that writes files"), "{err}");
    assert!(err.contains("cut off while writing a.txt"), "{err}");
    assert!(
        err.contains("drops every other uncommitted edit in the working copy, not only these"),
        "{err}"
    );
    assert!(
        err.contains("status cannot tell those from your own edits"),
        "{err}"
    );
    assert!(err.contains("M a.txt"), "{err}");
    let base = base_named(&err);
    // Only a forced checkout clears the record.
    let out = b.run(&["checkout", &base]);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        text(&out.stderr).contains("cut off while writing"),
        "{out:?}"
    );
    ok(&b.run(&["checkout", "--force", &base]));
    ok(&b.run(&["status"]));
    assert_eq!(
        fs::read(b.path("a.txt")).unwrap(),
        b"one\ntwo\nthree\nfour\nfive\nsix\nseven\n"
    );
    // Any files it added are not the base's: checkout leaves them, and the
    // hint says to delete them.
    let st = ok(&b.run(&["--json", "status"]));
    assert!(!st.contains("a.txt"), "{st}");
}

/// A merge killed while writing its files: commit refuses instead of making
/// a one-parent commit of the markers and names `leep merge --abort`, which
/// puts back what it wrote, and the merge run again ends in a commit with
/// both parents.
#[cfg(unix)]
#[test]
fn a_merge_killed_while_writing_is_not_committed_with_one_parent() {
    let mock = seeded();
    let b = Wc::new(&mock);
    b.write("a.txt", b"one\ntwo\n3\nfour\nfive\nsix\nseven\n");
    ok(&b.run(&["commit", "-m", "mine"]));
    let mine = head_of(&b);
    let main = mock.data.lock().unwrap().refs["main"];
    let mut files: Vec<(String, String)> = many_files();
    files.push((
        "a.txt".into(),
        "one\ntwo\nTHREE\nfour\nfive\nsix\nseven\n".into(),
    ));
    let triples: Vec<(&str, &str, FileKind)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), FileKind::Regular))
        .collect();
    let theirs = mock.seed(Some(main), &triples, &[]);
    let mut tries = 0;
    loop {
        tries += 1;
        assert!(tries <= 20, "the kill never landed inside the window");
        if kill_after_markers(&b, &["merge", "main"], "a.txt") {
            break;
        }
        ok(&b.run(&["merge", "--abort"]));
        ok(&b.run(&["checkout", "--force", &mine.to_string()]));
        let _ = fs::remove_dir_all(b.path("z"));
    }
    let out = b.run(&["commit", "-m", "merged"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        text(&out.stderr).contains("cut off while writing"),
        "{out:?}"
    );
    assert!(
        text(&out.stderr).contains("`leep merge --abort` puts them back"),
        "{out:?}"
    );
    assert_eq!(head_of(&b), mine);
    // The abort puts back what the merge wrote, the files it created
    // included, from the point where it was cut off.
    ok(&b.run(&["merge", "--abort"]));
    assert_eq!(
        fs::read(b.path("a.txt")).unwrap(),
        b"one\ntwo\n3\nfour\nfive\nsix\nseven\n"
    );
    assert!(
        fs::read_dir(b.path("z")).map_or(true, |mut d| d.next().is_none()),
        "files the merge created are left"
    );
    let merge = b.run(&["merge", "main"]);
    assert_eq!(merge.status.code(), Some(5), "{merge:?}");
    b.write("a.txt", b"one\ntwo\nTHREE 3\nfour\nfive\nsix\nseven\n");
    ok(&b.run(&["resolve", "a.txt"]));
    ok(&b.run(&["commit", "-m", "merged"]));
    let head = head_of(&b);
    let cs = mock.data.lock().unwrap().changesets[&head].clone();
    assert_eq!(cs.parents, [mine, theirs]);
}

fn head_of(b: &Wc) -> leep_core::ChangesetId {
    let log = ok(&b.run(&["--json", "log", "-n", "1"]));
    let v: serde_json::Value = serde_json::from_str(&log).unwrap();
    v["entries"][0]["id"].as_str().unwrap().parse().unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// A write that fails after others were made puts them back, and leaves
/// nothing on record.
#[cfg(unix)]
#[test]
fn a_failed_write_puts_back_what_was_written() {
    let mock = seeded();
    let a = Wc::new(&mock);
    let b = Wc::new(&mock);
    a.write("a.txt", b"one\ntwo\nTHREE\nfour\nfive\nsix\nseven\n");
    a.write("q/new.txt", b"new\n");
    let f = a.patch_file(&["diff"]);
    // `q` cannot be made: a.txt is written, then q/new.txt fails.
    fs::create_dir(b.path("q")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(b.path("q"), fs::Permissions::from_mode(0o500)).unwrap();
    let before = b.tree();
    let out = b.run(&["apply", f.path().to_str().unwrap()]);
    fs::set_permissions(b.path("q"), fs::Permissions::from_mode(0o700)).unwrap();
    if out.status.success() {
        eprintln!("skipped: the directory could be written (running as root?)");
        return;
    }
    assert_eq!(b.tree(), before);
    let st = ok(&b.run(&["--json", "status"]));
    let v: serde_json::Value = serde_json::from_str(&st).unwrap();
    assert_eq!(v["changes"], serde_json::json!([]), "{st}");
}

#[cfg(unix)]
#[test]
fn a_symlink_two_levels_up_is_not_read_or_written_through() {
    let mock = seeded();
    let b = Wc::new(&mock);
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir(outside.path().join("b")).unwrap();
    fs::write(outside.path().join("b/secret"), "s\n").unwrap();
    fs::create_dir(b.path("a")).unwrap();
    std::os::unix::fs::symlink(outside.path(), b.path("a/link")).unwrap();
    for text in [
        "--- a/a/link/b/secret\n+++ b/a/link/b/secret\n@@ -1 +1 @@\n-s\n+t\n".to_string(),
        adds("a/link/b/new"),
    ] {
        let err = refused(&apply_within(&b, &text, 20));
        assert!(err.contains("a/link is a symbolic link"), "{text}: {err}");
    }
    assert_eq!(fs::read(outside.path().join("b/secret")).unwrap(), b"s\n");
    assert_eq!(fs::read_dir(outside.path().join("b")).unwrap().count(), 1);
}

#[test]
fn a_patch_past_the_size_limit_is_refused() {
    let mock = seeded();
    let b = Wc::new(&mock);
    let body: String = (0..40_000).map(|i| format!("+line {i:026}\n")).collect();
    let text = format!("--- /dev/null\n+++ b/big.txt\n@@ -0,0 +1,40000 @@\n{body}");
    assert!(text.len() > 1 << 20);
    let err = refused(&b.apply(&text, &["--max-patch-mib", "1"]));
    assert!(err.contains("--max-patch-mib"), "{err}");
    assert!(!b.path("big.txt").exists());
    ok(&b.apply(&text, &["--max-patch-mib", "2"]));
    assert!(b.path("big.txt").exists());
}

#[test]
fn where_case_counts_a_txt_and_upper_a_txt_both_apply() {
    let mock = seeded();
    let b = Wc::new(&mock);
    if leep_cli::status::folds_case(b.dir.path()) {
        eprintln!("skipped: this file system ignores case");
        return;
    }
    let text = format!("{}{}", adds("x.txt"), adds("X.txt"));
    ok(&b.apply(&text, &[]));
    assert!(b.path("x.txt").exists() && b.path("X.txt").exists());
}

/// Header lines that contradict each other change nothing, and neither does
/// a mode line that does not match the file or turns a link into a file.
#[test]
fn a_patch_that_says_two_things_or_the_wrong_mode_changes_nothing() {
    let mock = seeded();
    let b = Wc::new(&mock);
    let before = b.tree();
    for (text, want) in [
        (
            "diff --git a/b.txt b/b.txt\ndeleted file mode 100644\n--- a/b.txt\n+++ b/b.txt\n\
@@ -1 +0,0 @@\n-to be deleted\n",
            "says it has none",
        ),
        (
            "diff --git a/b.txt b/b.txt\nnew file mode 100644\n--- a/b.txt\n+++ b/b.txt\n\
@@ -0,0 +1 @@\n+x\n",
            "says it has none",
        ),
        (
            "new file mode 100755\n--- /dev/null\n+++ b/new.sh\n@@ -0,0 +1 @@\n+x\n",
            "outside a file block",
        ),
        (
            "diff --git i/a.txt w/a.txt\n--- i/a.txt\n+++ w/a.txt\n@@ -1 +1 @@\n-one\n+ONE\n",
            "default prefixes",
        ),
    ] {
        let err = refused(&b.apply(text, &[]));
        assert!(err.contains(want), "{text}: {err}");
        assert_eq!(b.tree(), before);
    }
    // A mode the file does not have keeps it as it is, as a content that
    // differs does.
    let out = b.apply(
        "diff --git a/run.sh b/run.sh\nold mode 100755\nnew mode 100644\n",
        &[],
    );
    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    assert!(
        said.contains("its mode is 100644, not the 100755"),
        "{said}"
    );
    assert_eq!(b.tree(), before);
}

#[cfg(unix)]
#[test]
fn a_mode_line_does_not_turn_a_symlink_into_a_file() {
    let mock = seeded();
    let b = Wc::new(&mock);
    std::os::unix::fs::symlink("a.txt", b.path("lnk")).unwrap();
    let before = b.tree();
    let err = refused(&b.apply(
        "diff --git a/lnk b/lnk\nold mode 120000\nnew mode 100755\n",
        &[],
    ));
    assert!(err.contains("between a symbolic link and a file"), "{err}");
    assert_eq!(b.tree(), before);
}

/// A git block renaming `from` to `to` whole.
fn renames(from: &str, to: &str) -> String {
    format!(
        "diff --git a/{from} b/{to}\nsimilarity index 100%\nrename from {from}\nrename to {to}\n"
    )
}

#[test]
fn a_rename_swap_or_cycle_moves_every_file() {
    let mock = seeded();
    let b = Wc::new(&mock);
    let before = b.tree();
    let (a, c) = (&before["a.txt"].0, &before["c.txt"].0);
    // git diff -B -M writes a swap as two renames.
    ok(&b.apply(
        &format!("{}{}", renames("a.txt", "c.txt"), renames("c.txt", "a.txt")),
        &[],
    ));
    let after = b.tree();
    assert_eq!(&after["a.txt"].0, c);
    assert_eq!(&after["c.txt"].0, a);
    assert_eq!(after.len(), before.len());

    // A cycle of three.
    let b = Wc::new(&mock);
    let text = format!(
        "{}{}{}",
        renames("a.txt", "b.txt"),
        renames("b.txt", "c.txt"),
        renames("c.txt", "a.txt")
    );
    ok(&b.apply(&text, &[]));
    let after = b.tree();
    assert_eq!(after["b.txt"].0, before["a.txt"].0);
    assert_eq!(after["c.txt"].0, before["b.txt"].0);
    assert_eq!(after["a.txt"].0, before["c.txt"].0);
    assert_eq!(after.len(), before.len());
}

#[test]
fn an_add_does_not_replace_a_deletion_that_was_kept() {
    let mock = seeded();
    let b = Wc::new(&mock);
    b.write("b.txt", b"local edit\n");
    let before = b.tree();
    let text = "diff --git a/b.txt b/b.txt\ndeleted file mode 100644\n--- a/b.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-to be deleted\ndiff --git a/b.txt b/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/b.txt\n@@ -0,0 +1 @@\n+new\n";
    let out = b.apply(text, &[]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("it differs from what the patch deletes"),
        "{said}"
    );
    assert!(said.contains("frees b.txt kept the file there"), "{said}");
    assert_eq!(b.tree(), before);

    // A rename whose source is kept, and an add of that source.
    let b = Wc::new(&mock);
    let before = b.tree();
    let text = "diff --git a/c.txt b/d.txt\nold mode 100755\nnew mode 100755\nsimilarity index 100%\nrename from c.txt\nrename to d.txt\ndiff --git a/c.txt b/c.txt\nnew file mode 100644\n--- /dev/null\n+++ b/c.txt\n@@ -0,0 +1 @@\n+new\n";
    let out = b.apply(text, &[]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    assert_eq!(b.tree(), before);
}

#[test]
fn an_ignored_file_is_not_the_patchs_to_rename_or_delete() {
    let mock = seeded();
    let b = Wc::new(&mock);
    b.write(".leepignore", b"*.log\n");
    b.write("x.log", b"kept out\n");
    let before = b.tree();
    let err = refused(&b.apply(&renames("x.log", "y.log"), &[]));
    assert!(err.contains("x.log is ignored"), "{err}");
    let del = "--- a/x.log\n+++ /dev/null\n@@ -1 +0,0 @@\n-kept out\n";
    let err = refused(&b.apply(del, &[]));
    assert!(err.contains("x.log is ignored"), "{err}");
    assert_eq!(b.tree(), before);
}

#[test]
fn a_hunk_ending_the_file_is_not_joined_to_the_next_line() {
    let mock = seeded();
    let b = Wc::new(&mock);
    // The patch says `one` is the last line and ends with no newline.
    let text = "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+ONE\n\\ No newline at end of file\n";
    let out = b.apply(text, &[]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    let now = String::from_utf8(b.tree()["a.txt"].0.clone()).unwrap();
    assert!(!now.contains("ONEtwo"), "{now}");
}

#[test]
fn a_hunk_with_nothing_to_place_it_by_goes_only_into_an_empty_file() {
    let mock = seeded();
    let b = Wc::new(&mock);
    let before = b.tree();
    // diff -U0: an insertion after line 2, with no context.
    let err = refused(&b.apply("--- a/a.txt\n+++ b/a.txt\n@@ -2,0 +3 @@\n+new\n", &[]));
    assert!(err.contains("no context and removes no line"), "{err}");
    assert_eq!(b.tree(), before);
    // Into a new file, or an empty one, it has one place.
    ok(&b.apply(&adds("n.txt"), &[]));
    b.write("e.txt", b"");
    ok(&b.apply("--- a/e.txt\n+++ b/e.txt\n@@ -0,0 +1 @@\n+x\n", &[]));
    assert_eq!(b.tree()["e.txt"].0, b"x\n");
}

#[test]
fn check_refuses_what_the_real_run_refuses() {
    let mock = seeded();
    let b = Wc::new(&mock);
    // A file where a directory is that keeps an ignored file, which only
    // the write sees: --check must refuse as it does.
    b.write(".leepignore", b"*.log\n");
    b.write("src/x.log", b"ignored\n");
    let text = format!(
        "--- a/src/keep.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-fn main() {{}}\n{}",
        adds("src")
    );
    let before = b.tree();
    let checked = b.apply(&text, &["--check"]);
    let real = b.apply(&text, &[]);
    assert_ne!(real.status.code(), Some(0), "{real:?}");
    assert!(
        String::from_utf8_lossy(&real.stderr).contains("src/x.log in it stays"),
        "{real:?}"
    );
    assert_eq!(checked.status.code(), real.status.code(), "{checked:?}");
    assert!(
        String::from_utf8_lossy(&checked.stderr).contains("src/x.log in it stays"),
        "{checked:?}"
    );
    assert_eq!(b.tree(), before);
}

#[test]
fn a_file_under_a_path_the_patch_deletes_gets_a_sentence() {
    let mock = seeded();
    let b = Wc::new(&mock);
    // b.txt is a file; b.txt/x under it, while b.txt stays.
    let err = refused(&b.apply(&adds("b.txt/x"), &[]));
    assert!(!err.contains("os error"), "{err}");
    assert!(err.contains("b.txt is a file, not a directory"), "{err}");
    // Deleting it and adding a file under it applies.
    let text = format!(
        "--- a/b.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-to be deleted\n{}",
        adds("b.txt/x")
    );
    ok(&b.apply(&text, &[]));
    assert_eq!(b.tree()["b.txt/x"].0, b"x\n");
}

#[test]
fn a_deletion_is_kept_with_the_block_that_makes_its_path_again() {
    let mock = seeded();
    let b = Wc::new(&mock);
    let before = b.tree();
    // b.txt's deletion matches, but the rename onto it says a mode c.txt
    // does not have, so it is kept: b.txt must stay too.
    let text = "diff --git a/b.txt b/b.txt\ndeleted file mode 100644\n--- a/b.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-to be deleted\ndiff --git a/c.txt b/b.txt\nold mode 100755\nnew mode 100755\nsimilarity index 100%\nrename from c.txt\nrename to b.txt\n";
    let out = b.apply(text, &[]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("makes b.txt again was kept"), "{said}");
    assert_eq!(b.tree(), before);
}

#[cfg(unix)]
#[test]
fn a_rename_onto_the_same_content_with_another_mode_is_refused() {
    let mock = seeded();
    let b = Wc::new(&mock);
    b.write("d.txt", b"moved\nwith\nthese\nlines\n");
    chmod_x(&b.path("d.txt"));
    let before = b.tree();
    let err = refused(&b.apply(&renames("c.txt", "d.txt"), &[]));
    assert!(err.contains("d.txt already exists"), "{err}");
    assert_eq!(b.tree(), before);
}

#[test]
fn check_agrees_on_an_ignored_file_and_an_empty_directory_in_the_way() {
    let mock = seeded();
    // An ignored file d, and a patch adding d/x.
    let b = Wc::new(&mock);
    b.write(".leepignore", b"d\n");
    b.write("d", b"ignored\n");
    let before = b.tree();
    let checked = b.apply(&adds("d/x"), &["--check"]);
    let real = b.apply(&adds("d/x"), &[]);
    assert_eq!(real.status.code(), Some(1), "{real:?}");
    assert!(
        String::from_utf8_lossy(&real.stderr).contains("d is a file, not a directory"),
        "{real:?}"
    );
    assert_eq!(checked.status.code(), real.status.code(), "{checked:?}");
    assert_eq!(checked.stderr, real.stderr);
    assert_eq!(b.tree(), before);

    // A directory holding only an empty directory, where a file goes.
    let b = Wc::new(&mock);
    fs::create_dir_all(b.path("e/sub")).unwrap();
    let checked = b.apply(&adds("e"), &["--check"]);
    let real = b.apply(&adds("e"), &[]);
    assert_eq!(real.status.code(), Some(1), "{real:?}");
    assert!(
        String::from_utf8_lossy(&real.stderr).contains("the empty directory e/sub in it stays"),
        "{real:?}"
    );
    assert_eq!(checked.status.code(), real.status.code(), "{checked:?}");
    assert_eq!(checked.stderr, real.stderr);
    assert!(b.path("e/sub").is_dir());
    // Once it is gone the file goes there.
    fs::remove_dir(b.path("e/sub")).unwrap();
    let err = refused(&b.apply(&adds("e"), &[]));
    assert!(err.contains("e is a directory, and it is empty"), "{err}");
    fs::remove_dir(b.path("e")).unwrap();
    ok(&b.apply(&adds("e"), &[]));
}

#[test]
fn a_plain_diff_carries_empty_and_executable_files_and_mode_flips() {
    let mock = seeded();
    let a = Wc::new(&mock);
    let b = Wc::new(&mock);
    // A mode flip with no hunk, then another file's hunk; an empty file
    // added and one emptied then deleted; an executable added.
    #[cfg(unix)]
    chmod_x(&a.path("a.txt"));
    a.write("b.txt", b"changed\n");
    a.write("empty", b"");
    a.write("new.sh", b"echo new\n");
    #[cfg(unix)]
    chmod_x(&a.path("new.sh"));
    let patch = a.patch_file(&["diff"]);
    let text = fs::read_to_string(patch.path()).unwrap();
    assert!(
        text.contains("diff --git a/empty b/empty\nnew file mode 100644\n"),
        "{text}"
    );
    ok(&b.run(&["apply", patch.path().to_str().unwrap()]));
    assert_eq!(b.tree(), a.tree());

    // And an empty file deleted.
    let c = Wc::new(&mock);
    c.write("empty", b"");
    ok(&c.run(&["commit", "-m", "empty"]));
    let d = Wc::new(&mock);
    ok(&d.run(&["checkout", "--force", &head_of(&c).to_string()]));
    fs::remove_file(c.path("empty")).unwrap();
    let patch = c.patch_file(&["diff"]);
    let text = fs::read_to_string(patch.path()).unwrap();
    assert_eq!(
        text,
        "diff --git a/empty b/empty\ndeleted file mode 100644\nindex e69de29..0000000\n"
    );
    ok(&d.run(&["apply", patch.path().to_str().unwrap()]));
    assert!(!d.path("empty").exists());
}

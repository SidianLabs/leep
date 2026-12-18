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
            .args(args)
            .output()
            .unwrap()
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
        if p.is_dir() {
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
    assert!(text.contains("renamed: c.txt -> d.txt"), "{text}");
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

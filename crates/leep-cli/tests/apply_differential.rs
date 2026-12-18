//! `leep apply` against what the diff tools write, on random trees: a
//! patch from `leep diff --binary`, and where git is on PATH from `git
//! diff` (with and without `--binary` and `--no-prefix`) and `git
//! format-patch`, applied to tree A gives tree B, or is refused and leaves
//! A as it was. Never anything else. Paths are chosen to be read wrong: `a/`
//! and `b/` directories, ` b/` and ` -> ` inside names, spaces, a tab, a
//! quote, a backslash, non-ASCII.
//!
//! `LEEP_APPLY_DIFF_CASES` sets the number of cases (default 60), and
//! `LEEP_APPLY_DIFF_SEED` runs one case. A failure names its seed.
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

/// File paths a case draws from; none is a directory of another.
const NAMES: &[&str] = &[
    "f",
    "a/x",
    "a/a/w",
    "b/y",
    "b/a/x",
    "s p",
    "dir/s p",
    "x -> y",
    "q b/r",
    "m n/b/o",
    "t\tab",
    "quo\"te",
    "back\\slash",
    "é",
    "dir/b/z",
    "a b/c",
];

const WORDS: &[&str] = &[
    "alpha",
    "beta",
    "gamma",
    "delta",
    "",
    "  indented",
    "x -> y",
    "a/b",
];

/// xorshift64*: enough to vary the trees, with no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

#[derive(Clone, PartialEq, Debug)]
struct File {
    body: String,
    exec: bool,
}

type Tree = BTreeMap<String, File>;

fn body(rng: &mut Rng) -> String {
    if rng.chance(15) {
        // Binary: a NUL byte makes it so for both leep and git.
        let n = 1 + rng.below(40);
        return (0..n)
            .map(|i| char::from((i * 7 + rng.below(5)) as u8 % 128))
            .collect::<String>()
            + "\0";
    }
    let mut s = String::new();
    for _ in 0..1 + rng.below(8) {
        s.push_str(WORDS[rng.below(WORDS.len())]);
        s.push('\n');
    }
    if rng.chance(15) {
        s.pop();
        s.push_str("end");
    }
    s
}

fn tree_a(rng: &mut Rng) -> Tree {
    let mut t = Tree::new();
    for name in NAMES {
        if rng.chance(45) {
            t.insert(
                name.to_string(),
                File {
                    body: body(rng),
                    exec: rng.chance(15),
                },
            );
        }
    }
    if t.is_empty() {
        t.insert(
            "f".into(),
            File {
                body: "one\n".into(),
                exec: false,
            },
        );
    }
    t
}

/// A changed: edits, deletes, renames (kept similar, so they are found as
/// renames), mode flips and new files.
fn tree_b(rng: &mut Rng, a: &Tree) -> Tree {
    let mut b = a.clone();
    let mut free: Vec<&str> = NAMES
        .iter()
        .copied()
        .filter(|n| !a.contains_key(*n))
        .collect();
    for (name, f) in a {
        match rng.below(6) {
            0 => {
                b.remove(name);
            }
            1 => {
                let g = b.get_mut(name).unwrap();
                g.body.push_str("changed\n");
            }
            2 if !free.is_empty() => {
                let to = free.remove(rng.below(free.len()));
                let mut g = b.remove(name).unwrap();
                if rng.chance(50) && !g.body.contains('\0') {
                    g.body.push_str("moved\n");
                }
                b.insert(to.to_string(), g);
            }
            3 => b.get_mut(name).unwrap().exec = !f.exec,
            4 => b.get_mut(name).unwrap().body = body(rng),
            _ => {}
        }
    }
    for _ in 0..rng.below(3) {
        if free.is_empty() {
            break;
        }
        let to = free.remove(rng.below(free.len()));
        b.insert(
            to.to_string(),
            File {
                body: body(rng),
                exec: rng.chance(15),
            },
        );
    }
    b
}

struct Wc<'a> {
    mock: &'a Mock,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl<'a> Wc<'a> {
    /// A working copy at `at`.
    fn at(mock: &'a Mock, at: &str) -> Wc<'a> {
        let wc = Wc {
            mock,
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
        };
        ok(&wc.run(&["init"]), "init");
        ok(&wc.run(&["checkout", "--force", at]), "checkout");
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

    fn apply(&self, patch: &[u8]) -> Output {
        let f = tempfile::NamedTempFile::new().unwrap();
        fs::write(f.path(), patch).unwrap();
        self.run(&["apply", f.path().to_str().unwrap()])
    }

    fn tree(&self) -> Tree {
        read_tree(self.dir.path())
    }
}

fn ok(out: &Output, what: &str) -> String {
    assert!(out.status.success(), "{what}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn read_tree(root: &Path) -> Tree {
    fn walk(root: &Path, dir: &Path, out: &mut Tree) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if rel == ".leep" || rel == ".git" {
                continue;
            }
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let exec = fs::metadata(&p).unwrap().permissions().mode() & 0o111 != 0;
                let body = String::from_utf8(fs::read(&p).unwrap()).unwrap();
                out.insert(rel, File { body, exec });
            }
        }
    }
    let mut out = Tree::new();
    walk(root, root, &mut out);
    out
}

fn write_tree(root: &Path, t: &Tree) {
    for (name, f) in t {
        let p = root.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, &f.body).unwrap();
        let mode = if f.exec { 0o755 } else { 0o644 };
        fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// Remove what `t` does not hold, and empty directories.
fn prune(root: &Path, t: &Tree) {
    for name in read_tree(root).keys() {
        if !t.contains_key(name) {
            fs::remove_file(root.join(name)).unwrap();
        }
    }
    fn empty_dirs(dir: &Path, top: bool) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() && !p.ends_with(".leep") && !p.ends_with(".git") {
                empty_dirs(&p, false);
            }
        }
        if !top && fs::read_dir(dir).unwrap().next().is_none() {
            fs::remove_dir(dir).unwrap();
        }
    }
    empty_dirs(root, true);
}

fn git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .unwrap()
}

fn have_git() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// git's patches of A to B: (what, text).
fn git_patches(a: &Tree, b: &Tree) -> Vec<(&'static str, Vec<u8>)> {
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    assert!(git(r, &["init", "-q"]).status.success());
    write_tree(r, a);
    assert!(git(r, &["add", "-A"]).status.success());
    assert!(git(r, &["commit", "-q", "-m", "a"]).status.success());
    write_tree(r, b);
    prune(r, b);
    assert!(git(r, &["add", "-A"]).status.success());
    let mut out = Vec::new();
    for (what, args) in [
        (
            "git diff --binary",
            &["diff", "--cached", "-M", "--binary"][..],
        ),
        (
            "git diff --binary --no-prefix",
            &["diff", "--cached", "-M", "--binary", "--no-prefix"],
        ),
        ("git diff", &["diff", "--cached", "-M"]),
    ] {
        out.push((what, git(r, args).stdout));
    }
    assert!(git(r, &["commit", "-q", "-m", "b"]).status.success());
    let mail = git(r, &["format-patch", "-1", "--stdout", "--binary", "-M"]).stdout;
    out.push(("git format-patch --binary", mail));
    out
}

fn kinds(t: &Tree) -> Vec<(&str, &str, FileKind)> {
    t.iter()
        .map(|(n, f)| {
            let k = if f.exec {
                FileKind::Executable
            } else {
                FileKind::Regular
            };
            (n.as_str(), f.body.as_str(), k)
        })
        .collect()
}

fn case(mock: &Mock, seed: u64, with_git: bool) {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let a = tree_a(&mut rng);
    let b = tree_b(&mut rng, &a);
    if a == b {
        return;
    }
    let id = mock
        .seed_on(&format!("case/{seed}"), None, &kinds(&a), &[])
        .to_string();
    let say = |what: &str, patch: &[u8], out: &Output| {
        format!(
            "seed {seed}, {what}\nA: {a:?}\nB: {b:?}\npatch:\n{}\nleep apply: {out:?}",
            String::from_utf8_lossy(patch)
        )
    };

    // leep diff --binary, made in a working copy at A changed to B.
    let made = Wc::at(mock, &id);
    write_tree(made.dir.path(), &b);
    prune(made.dir.path(), &b);
    let patch = made.run(&["diff", "--binary"]);
    assert!(patch.status.success(), "seed {seed}: leep diff: {patch:?}");
    let wc = Wc::at(mock, &id);
    let out = wc.apply(&patch.stdout);
    assert!(
        out.status.success(),
        "{}",
        say("leep diff --binary", &patch.stdout, &out)
    );
    assert_eq!(
        wc.tree(),
        b,
        "{}",
        say("leep diff --binary", &patch.stdout, &out)
    );

    if with_git {
        for (what, patch) in git_patches(&a, &b) {
            let wc = Wc::at(mock, &id);
            let out = wc.apply(&patch);
            if out.status.success() {
                assert_eq!(wc.tree(), b, "{}", say(what, &patch, &out));
            } else {
                assert_eq!(out.status.code(), Some(1), "{}", say(what, &patch, &out));
                assert_eq!(wc.tree(), a, "{}", say(what, &patch, &out));
            }
        }
    }
}

#[test]
fn patches_of_random_trees_apply_exactly_or_not_at_all() {
    let mock = Mock::start();
    // `leep init` takes main.
    mock.seed(None, &[("README", "seed\n", FileKind::Regular)], &[]);
    let with_git = have_git();
    if !with_git {
        eprintln!("git not found: only leep's own patches are checked");
    }
    if let Some(seed) = std::env::var("LEEP_APPLY_DIFF_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        case(&mock, seed, with_git);
        return;
    }
    let cases: u64 = std::env::var("LEEP_APPLY_DIFF_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    for seed in 0..cases {
        case(&mock, seed, with_git);
    }
}

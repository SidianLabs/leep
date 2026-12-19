//! `leep apply` against what the diff tools write, on random trees: a
//! patch from `leep diff --binary`, and where git is on PATH from `git
//! diff` (with and without `--binary` and `--no-prefix`) and `git
//! format-patch`, applied to tree A gives tree B, or is refused and leaves
//! A as it was. Never anything else. Paths are chosen to be read wrong: `a/`
//! and `b/` directories, ` b/` and ` -> ` inside names, spaces, a tab, a
//! quote, a backslash, non-ASCII.
//!
//! Trees hold empty files, CRLF lines, symlinks, a bare `x` beside `a/x`,
//! and a file that replaces a directory. Each case also changes or adds one
//! header line of git's patch: `leep apply` must refuse it or do what `git
//! apply` does with it.
//!
//! `LEEP_APPLY_DIFF_CASES` sets the number of cases (default 60), and
//! `LEEP_APPLY_DIFF_SEED` runs one case. A failure names its seed. Without
//! git only leep's own patches are checked, which fails when `CI` or
//! `LEEP_TEST_REQUIRE_GIT` is set.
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
    "x",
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
    /// A symlink's target when `link`.
    body: String,
    exec: bool,
    link: bool,
}

impl File {
    fn new(body: String, exec: bool) -> File {
        File {
            body,
            exec,
            link: false,
        }
    }
}

/// Symlink targets: none is in the tree, so nothing is read through one.
const TARGETS: &[&str] = &["nowhere", "../out", "t -> u"];

/// A file of `rng`'s choice: mostly text, some binary, empty or a link.
fn file(rng: &mut Rng) -> File {
    if rng.chance(8) {
        return File {
            body: TARGETS[rng.below(TARGETS.len())].to_string(),
            exec: false,
            link: true,
        };
    }
    File::new(body(rng), rng.chance(15))
}

type Tree = BTreeMap<String, File>;

fn body(rng: &mut Rng) -> String {
    if rng.chance(5) {
        return String::new();
    }
    if rng.chance(15) {
        // Binary: a NUL byte makes it so for both leep and git.
        let n = 1 + rng.below(40);
        return (0..n)
            .map(|i| char::from((i * 7 + rng.below(5)) as u8 % 128))
            .collect::<String>()
            + "\0";
    }
    let mut s = String::new();
    let crlf = rng.chance(10);
    for _ in 0..1 + rng.below(8) {
        s.push_str(WORDS[rng.below(WORDS.len())]);
        s.push_str(if crlf { "\r\n" } else { "\n" });
    }
    if rng.chance(15) {
        s.pop();
        s.push_str("end");
    } else if rng.chance(10) {
        // A bare `\r` ends the file: no `\n` after it.
        s.pop();
        if !s.ends_with('\r') {
            s.push('\r');
        }
    }
    s
}

fn tree_a(rng: &mut Rng) -> Tree {
    let mut t = Tree::new();
    for name in NAMES {
        if rng.chance(45) {
            t.insert(name.to_string(), file(rng));
        }
    }
    if t.is_empty() {
        t.insert("f".into(), File::new("one\n".into(), false));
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
            1 if !f.link => {
                let g = b.get_mut(name).unwrap();
                g.body.push_str("changed\n");
            }
            2 if !free.is_empty() => {
                let to = free.remove(rng.below(free.len()));
                let mut g = b.remove(name).unwrap();
                if !g.link && rng.chance(50) && !g.body.contains('\0') {
                    g.body.push_str("moved\n");
                }
                // A rename with a mode change.
                if !g.link && rng.chance(25) {
                    g.exec = !g.exec;
                }
                b.insert(to.to_string(), g);
            }
            3 if !f.link => b.get_mut(name).unwrap().exec = !f.exec,
            4 => *b.get_mut(name).unwrap() = file(rng),
            _ => {}
        }
    }
    // An empty file added: a block with no hunk at all.
    if rng.chance(10) && !free.is_empty() {
        let to = free.remove(rng.below(free.len()));
        b.insert(to.to_string(), File::new(String::new(), rng.chance(20)));
    }
    for _ in 0..rng.below(3) {
        if free.is_empty() {
            break;
        }
        let to = free.remove(rng.below(free.len()));
        b.insert(to.to_string(), file(rng));
    }
    // Contents swapped between two files, or rotated among three, as
    // `git diff -B -M` writes with renames.
    let plain: Vec<String> = b
        .iter()
        .filter(|(_, f)| !f.link)
        .map(|(k, _)| k.clone())
        .collect();
    let n = if rng.chance(15) {
        2
    } else if rng.chance(10) {
        3
    } else {
        0
    };
    if n > 0 && plain.len() >= n {
        let mut picked: Vec<String> = Vec::new();
        while picked.len() < n {
            let k = plain[rng.below(plain.len())].clone();
            if !picked.contains(&k) {
                picked.push(k);
            }
        }
        let first = b[&picked[0]].clone();
        for i in 0..n - 1 {
            let next = b[&picked[i + 1]].clone();
            b.insert(picked[i].clone(), next);
        }
        b.insert(picked[n - 1].clone(), first);
    }
    // A file where a directory was.
    if rng.chance(15) && b.keys().any(|k| k.starts_with("dir/")) {
        b.retain(|k, _| !k.starts_with("dir/"));
        b.insert("dir".into(), file(rng));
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
            let meta = fs::symlink_metadata(&p).unwrap();
            if meta.file_type().is_symlink() {
                let body = fs::read_link(&p).unwrap().to_string_lossy().into_owned();
                out.insert(
                    rel,
                    File {
                        body,
                        exec: false,
                        link: true,
                    },
                );
            } else if meta.is_dir() {
                walk(root, &p, out);
            } else {
                let exec = meta.permissions().mode() & 0o111 != 0;
                let body = String::from_utf8(fs::read(&p).unwrap()).unwrap();
                out.insert(rel, File::new(body, exec));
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
        if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
            fs::remove_dir_all(&p).unwrap();
        } else if fs::symlink_metadata(&p).is_ok() {
            fs::remove_file(&p).unwrap();
        }
        if f.link {
            std::os::unix::fs::symlink(&f.body, &p).unwrap();
            continue;
        }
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
        (
            "git diff --binary -B -M",
            &["diff", "--cached", "-B", "-M", "--binary"],
        ),
        (
            "git diff --binary, diff.mnemonicPrefix",
            &[
                "-c",
                "diff.mnemonicPrefix=true",
                "diff",
                "--cached",
                "-M",
                "--binary",
            ],
        ),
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
            let k = if f.link {
                FileKind::Symlink
            } else if f.exec {
                FileKind::Executable
            } else {
                FileKind::Regular
            };
            (n.as_str(), f.body.as_str(), k)
        })
        .collect()
}

/// How often each kind of patch applied and was refused, and why.
#[derive(Debug, Default)]
struct Count {
    ok: u64,
    no: u64,
    why: BTreeMap<String, u64>,
}

impl Count {
    fn refused(&mut self, out: &Output) {
        self.no += 1;
        let e = String::from_utf8_lossy(&out.stderr);
        // The reason without the paths and numbers that vary by case.
        let mut reason: String = e
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .map(|c| if c.is_ascii_digit() { '#' } else { c })
            .collect();
        reason.truncate(120);
        *self.why.entry(reason).or_default() += 1;
    }
}

type Tally = BTreeMap<&'static str, Count>;

fn case(mock: &Mock, seed: u64, with_git: bool, tally: &mut Tally) {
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

    // leep diff without --binary: the same, or refused for a binary file,
    // changing nothing. An empty file added or deleted is in it too.
    let plain = made.run(&["diff"]);
    assert!(plain.status.success(), "seed {seed}: leep diff: {plain:?}");
    let wc = Wc::at(mock, &id);
    let out = wc.apply(&plain.stdout);
    let t = tally.entry("leep diff").or_default();
    let msg = || say("leep diff", &plain.stdout, &out);
    if out.status.success() {
        assert_eq!(wc.tree(), b, "{}", msg());
        t.ok += 1;
    } else {
        assert_eq!(out.status.code(), Some(1), "{}", msg());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("--binary"),
            "{}",
            msg()
        );
        assert_eq!(wc.tree(), a, "{}", msg());
        t.refused(&out);
    }

    if with_git {
        let patches = git_patches(&a, &b);
        for (what, patch) in &patches {
            let wc = Wc::at(mock, &id);
            let out = wc.apply(patch);
            let t = tally.entry(what).or_default();
            if out.status.success() {
                assert_eq!(wc.tree(), b, "{}", say(what, patch, &out));
                t.ok += 1;
            } else {
                assert_eq!(out.status.code(), Some(1), "{}", say(what, patch, &out));
                assert_eq!(wc.tree(), a, "{}", say(what, patch, &out));
                if std::env::var_os("LEEP_APPLY_DIFF_SEED").is_some() {
                    eprintln!("refused: {}", say(what, patch, &out));
                }
                t.refused(&out);
            }
        }
        // A local edit of a file the patch changes, over git's patch with
        // deltas both ways and swaps written as renames.
        let (_, broken) = patches
            .iter()
            .find(|(w, _)| *w == "git diff --binary -B -M")
            .unwrap();
        local_edit(mock, &id, seed, &mut rng, &a, &b, broken, tally);
        // One header line of git's patch changed or added: refused, or
        // what git apply makes of it.
        let (_, good) = &patches[0];
        if let Some((how, bad)) = mutate(&mut rng, &String::from_utf8_lossy(good)) {
            let what = "mutated";
            let wc = Wc::at(mock, &id);
            let out = wc.apply(bad.as_bytes());
            let t = tally.entry(what).or_default();
            if out.status.success() {
                let theirs = git_apply(&a, bad.as_bytes());
                let msg = say(&format!("{what} ({how})"), bad.as_bytes(), &out);
                assert_eq!(Some(wc.tree()), theirs, "git apply differs: {msg}");
                t.ok += 1;
            } else {
                let msg = say(&format!("{what} ({how})"), bad.as_bytes(), &out);
                match out.status.code() {
                    Some(1) => assert_eq!(wc.tree(), a, "{msg}"),
                    // A file kept as it is, named in the report: told, not
                    // silent.
                    Some(5) => {
                        let said = String::from_utf8_lossy(&out.stdout);
                        assert!(said.contains("kept as it is"), "{msg}");
                    }
                    _ => panic!("{msg}"),
                }
                t.refused(&out);
            }
        }
    }
}

/// `patch` applied over A with one file the patch changes edited first.
/// The edit is never lost without a word: the apply refuses and changes
/// nothing, or the edited content is still in the working copy (the file
/// kept, between conflict markers, or moved by a rename).
#[allow(clippy::too_many_arguments)]
fn local_edit(
    mock: &Mock,
    id: &str,
    seed: u64,
    rng: &mut Rng,
    a: &Tree,
    b: &Tree,
    patch: &[u8],
    tally: &mut Tally,
) {
    let changed: Vec<&String> = a
        .iter()
        .filter(|(k, f)| !f.link && b.get(*k) != Some(f))
        .map(|(k, _)| k)
        .collect();
    if changed.is_empty() {
        return;
    }
    let path = changed[rng.below(changed.len())].clone();
    let old = &a[&path];
    let binary = old.body.contains('\0');
    // A binary file keeps its length, so a delta's length check passes.
    let edited = if binary {
        let n = old.body.len();
        old.body
            .bytes()
            .enumerate()
            .map(|(i, c)| char::from(if i + 1 == n { c } else { c ^ 1 }))
            .collect()
    } else {
        "local edit\n".to_string()
    };
    let mut a2 = a.clone();
    a2.insert(path.clone(), File::new(edited.clone(), old.exec));
    let wc = Wc::at(mock, id);
    write_tree(wc.dir.path(), &a2);
    let out = wc.apply(patch);
    let now = wc.tree();
    let msg = format!(
        "seed {seed}, local edit of {path} to {edited:?}\nA: {a:?}\nB: {b:?}\npatch:\n{}\n\
         leep apply: {out:?}\nafter: {now:?}",
        String::from_utf8_lossy(patch)
    );
    let t = tally.entry("local edit").or_default();
    match out.status.code() {
        Some(1) => {
            assert_eq!(now, a2, "{msg}");
            t.refused(&out);
        }
        Some(0 | 5) => {
            let kept = now.values().any(|f| {
                !f.link
                    && if binary {
                        f.body == edited
                    } else {
                        f.body.contains("local edit")
                    }
            });
            assert!(kept, "the local edit was lost: {msg}");
            t.ok += 1;
        }
        _ => panic!("{msg}"),
    }
}

/// `patch` with one header line of one block changed, or one added: how,
/// and the text. `None` when it has no block.
fn mutate(rng: &mut Rng, patch: &str) -> Option<(String, String)> {
    let lines: Vec<&str> = patch.split_inclusive('\n').collect();
    let starts: Vec<usize> = (0..lines.len())
        .filter(|&i| lines[i].starts_with("diff --git "))
        .collect();
    let at = *starts.get(rng.below(starts.len().max(1)))?;
    // The block's header: up to its first hunk or binary part.
    let end = (at + 1..lines.len())
        .find(|&i| {
            lines[i].starts_with("@@ ")
                || lines[i].starts_with("GIT binary patch")
                || lines[i].starts_with("diff --git ")
        })
        .unwrap_or(lines.len());
    let path = |l: &str| l.split_whitespace().nth(1).unwrap_or("x").to_string();
    let added = [
        "new file mode 100644\n",
        "deleted file mode 100644\n",
        "old mode 100755\n",
        "new mode 100755\n",
        "new mode 120000\n",
        "rename from f\n",
        "rename to f\n",
        "similarity index 50%\n",
    ];
    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    let how;
    match rng.below(3) {
        0 => {
            let l = added[rng.below(added.len())];
            out.insert(at + 1 + rng.below(end - at), l.to_string());
            how = format!("added {}", l.trim_end());
        }
        1 if end > at + 1 => {
            let i = at + 1 + rng.below(end - at - 1);
            let l = out[i].clone();
            let new = if let Some(r) = l.strip_prefix("--- ") {
                if r.starts_with("/dev/null") {
                    format!("--- a/{}\n", path(&out[at]).trim_start_matches("a/"))
                } else {
                    "--- /dev/null\n".to_string()
                }
            } else if let Some(r) = l.strip_prefix("+++ ") {
                if r.starts_with("/dev/null") {
                    format!("+++ b/{}\n", path(&out[at]).trim_start_matches("a/"))
                } else {
                    "+++ /dev/null\n".to_string()
                }
            } else if l.starts_with("rename ") || l.starts_with("new file") {
                l.replacen("mode 100644", "mode 100755", 1)
                    .replacen(" to ", " to z", 1)
            } else {
                l.replacen("100644", "100755", 1)
                    .replacen("100755\n", "100644\n", 1)
            };
            how = format!("changed {} to {}", l.trim_end(), new.trim_end());
            out[i] = new;
        }
        _ => {
            let l = out[at]
                .replacen("diff --git a/", "diff --git i/", 1)
                .replacen(" b/", " w/", 1);
            how = format!("changed the prefixes: {}", l.trim_end());
            out[at] = l;
        }
    }
    Some((how, out.concat()))
}

/// What `git apply` makes of `patch` on tree `a`, or `None` if it refuses.
fn git_apply(a: &Tree, patch: &[u8]) -> Option<Tree> {
    let repo = tempfile::tempdir().unwrap();
    let r = repo.path();
    assert!(git(r, &["init", "-q"]).status.success());
    write_tree(r, a);
    let f = tempfile::NamedTempFile::new().unwrap();
    fs::write(f.path(), patch).unwrap();
    let out = git(r, &["apply", f.path().to_str().unwrap()]);
    out.status.success().then(|| read_tree(r))
}

#[test]
fn patches_of_random_trees_apply_exactly_or_not_at_all() {
    let mock = Mock::start();
    // `leep init` takes main.
    mock.seed(None, &[("README", "seed\n", FileKind::Regular)], &[]);
    let with_git = have_git();
    if !with_git {
        let required = ["CI", "LEEP_TEST_REQUIRE_GIT"]
            .iter()
            .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty() && v != "0"));
        assert!(
            !required,
            "git is not on PATH, and CI or LEEP_TEST_REQUIRE_GIT is set"
        );
        eprintln!("git not found: only leep's own patches are checked");
    }
    let mut tally = Tally::new();
    if let Some(seed) = std::env::var("LEEP_APPLY_DIFF_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        case(&mock, seed, with_git, &mut tally);
        return;
    }
    let cases: u64 = std::env::var("LEEP_APPLY_DIFF_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    for seed in 0..cases {
        case(&mock, seed, with_git, &mut tally);
    }
    for (what, c) in &tally {
        eprintln!("{what}: {} applied, {} refused: {:?}", c.ok, c.no, c.why);
    }
    // A test that passes because every patch of a kind is refused checks
    // nothing: git's own patches must mostly apply. Those without
    // `--binary` are refused for every binary file, and mnemonic prefixes
    // always.
    if with_git && cases >= 30 {
        for (what, floor) in [
            ("git diff --binary", 90),
            ("git diff --binary --no-prefix", 90),
            ("git format-patch --binary", 90),
            ("git diff", 30),
        ] {
            let c = tally.get(what);
            let (ok, no) = c.map_or((0, 0), |c| (c.ok, c.no));
            assert!(
                ok * 100 >= floor * (ok + no),
                "{what}: {ok} applied, {no} refused, under {floor}%; why: {:?}",
                c.map(|c| &c.why)
            );
        }
    }
}

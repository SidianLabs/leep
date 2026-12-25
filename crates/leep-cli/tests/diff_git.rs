//! `leep diff` prints what `git diff` prints, and `git apply` takes it
//! (ADR 0142). One tree with every kind of change is made twice, in a
//! scratch git repository and in a leep working copy against the mock
//! server; the two diffs are compared block by block, and leep's patch is
//! applied with `git apply` and `leep apply`.
//!
//! git must not read the machine's settings: its global and system files
//! are empty ones, and `core.autocrlf` and `core.quotePath` are set. A
//! missing git skips the tests on a developer's machine and fails them in
//! CI (`CI` set).
#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

/// A file of a tree: its path, kind and bytes.
type Spec = (&'static str, FileKind, &'static [u8]);

const R: FileKind = FileKind::Regular;
const X: FileKind = FileKind::Executable;
const L: FileKind = FileKind::Symlink;

/// Lines begin with a digit, so git finds no function name to print after
/// `@@` (leep prints none).
const TEN: &[u8] = b"1 a\n2 b\n3 c\n4 d\n5 e\n6 f\n7 g\n8 h\n9 i\n10 j\n";
const TEN_EDITED: &[u8] = b"1 a\n2 b\n3 c\n4 d\n5 E\n6 f\n7 g\n8 h\n9 i\n10 j\n";

fn before() -> Vec<Spec> {
    vec![
        ("mod.txt", R, b"1 one\n2 two\n3 three\n"),
        ("gone.txt", R, b"1 gone\n"),
        ("empty_gone", X, b""),
        ("flip", R, b"1 x\n"),
        ("ren_exact.txt", R, b"1 same\n2 same\n"),
        ("ren_edit.txt", R, TEN),
        ("link_to_file", L, b"target"),
        ("file_to_link", R, b"target"),
        ("bin.dat", R, b"\0\x01"),
        ("noeol.txt", R, b"1 a\n2 b"),
        ("sp ace.txt", R, b"1 x\n"),
        ("tab\there.txt", R, b"1 x\n"),
        ("é.txt", R, b"1 x\n"),
    ]
}

fn after() -> Vec<Spec> {
    vec![
        ("mod.txt", R, b"1 one\n2 TWO\n3 three\n"),
        ("empty_new", R, b""),
        ("flip", X, b"1 x\n"),
        ("moved/ren_exact.txt", R, b"1 same\n2 same\n"),
        ("ren_edit2.txt", R, TEN_EDITED),
        ("link_to_file", R, b"target"),
        ("file_to_link", L, b"target"),
        ("bin.dat", R, b"\0\x02"),
        ("newbin", R, b"\0new"),
        ("new.txt", R, b"1 new\n"),
        ("noeol.txt", R, b"1 a\n2 c"),
        ("sp ace.txt", R, b"1 y\n"),
        ("tab\there.txt", R, b"1 y\n"),
        ("é.txt", R, b"1 y\n"),
    ]
}

/// Make `dir` hold exactly `tree` (outside `.git` and `.leep`).
fn put(dir: &Path, tree: &[Spec]) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if name == ".git" || name == ".leep" {
            continue;
        }
        if fs::symlink_metadata(&p).unwrap().is_dir() {
            fs::remove_dir_all(&p).unwrap();
        } else {
            fs::remove_file(&p).unwrap();
        }
    }
    for (path, kind, body) in tree {
        let p = dir.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        match kind {
            FileKind::Symlink => {
                std::os::unix::fs::symlink(std::str::from_utf8(body).unwrap(), &p).unwrap()
            }
            _ => {
                fs::write(&p, body).unwrap();
                let mode = if *kind == X { 0o755 } else { 0o644 };
                fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
            }
        }
    }
}

/// git with no settings of the machine's.
struct Git {
    empty: tempfile::NamedTempFile,
    home: tempfile::TempDir,
}

impl Git {
    /// `None` where git is not installed, outside CI.
    fn new() -> Option<Git> {
        let found = Command::new("git").arg("--version").output().is_ok();
        if !found {
            assert!(
                std::env::var_os("CI").is_none(),
                "git is needed for these tests in CI"
            );
            eprintln!("skipped: git is not installed");
            return None;
        }
        Some(Git {
            empty: tempfile::NamedTempFile::new().unwrap(),
            home: tempfile::tempdir().unwrap(),
        })
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        let out = Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", self.empty.path())
            .env("GIT_CONFIG_SYSTEM", self.empty.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", self.home.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .args([
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.quotePath=false",
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// Whether `git ARGS` succeeds.
    fn ok(&self, dir: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", self.empty.path())
            .env("GIT_CONFIG_SYSTEM", self.empty.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", self.home.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .args(["-c", "core.autocrlf=false", "-c", "core.quotePath=false"])
            .args(args)
            .output()
            .unwrap()
            .status
            .success()
    }

    /// A repository holding `tree`, committed.
    fn repo(&self, tree: &[Spec]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        self.run(d.path(), &["init", "-q", "."]);
        put(d.path(), tree);
        self.run(d.path(), &["add", "-A"]);
        self.run(d.path(), &["commit", "-q", "-m", "before"]);
        d
    }

    /// The git tree id of what `dir` holds.
    fn tree_of(&self, dir: &Path) -> String {
        self.run(dir, &["add", "-A"]);
        let out = self.run(dir, &["write-tree"]);
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }
}

fn leep(cache: &Path, dir: &Path, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    let out = c
        .current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "leep {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// A leep working copy of `tree`, seeded as `main` on `mock`.
fn working_copy(mock: &Mock, cache: &Path, tree: &[Spec]) -> tempfile::TempDir {
    let files: Vec<(&str, &str, FileKind)> = tree
        .iter()
        .map(|(p, k, b)| (*p, std::str::from_utf8(b).unwrap(), *k))
        .collect();
    if mock.data.lock().unwrap().refs.is_empty() {
        mock.seed(None, &files, &[]);
    }
    let d = tempfile::tempdir().unwrap();
    leep(cache, d.path(), &["--server", &mock.url, "init", "."]);
    d
}

/// The blocks of a patch, each from its `diff --git` line, sorted (git and
/// leep may order a rename's block differently), with the similarity score
/// left out: leep's (ADR 0016) and git's are computed differently.
fn blocks(patch: &str) -> Vec<String> {
    let mut out: Vec<String> = split(patch)
        .iter()
        .map(|b| {
            b.split_inclusive('\n')
                .map(|l| {
                    if l.starts_with("similarity index ") {
                        "similarity index N%\n"
                    } else {
                        l
                    }
                })
                .collect()
        })
        .collect();
    out.sort();
    out
}

/// The blocks of a patch as they are, in order.
fn split(patch: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in patch.split_inclusive('\n') {
        if line.starts_with("diff --git ") || out.is_empty() {
            out.push(String::new());
        }
        out.last_mut().unwrap().push_str(line);
    }
    out
}

/// What `git diff` prints for the change from `before` to `after`.
fn git_diff(git: &Git, before: &[Spec], after: &[Spec], binary: bool) -> String {
    let repo = git.repo(before);
    put(repo.path(), after);
    git.run(repo.path(), &["add", "-A"]);
    let mut args = vec!["diff", "--cached", "-M"];
    if binary {
        args.push("--binary");
    }
    String::from_utf8(git.run(repo.path(), &args).stdout).unwrap()
}

fn text(out: Output) -> String {
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn the_working_copy_diff_is_what_git_prints() {
    let Some(git) = Git::new() else { return };
    let mock = Mock::start();
    let cache = tempfile::tempdir().unwrap();
    let wc = working_copy(&mock, cache.path(), &before());
    put(wc.path(), &after());
    let ours = text(leep(cache.path(), wc.path(), &["diff"]));
    let theirs = git_diff(&git, &before(), &after(), false);
    assert_eq!(
        blocks(&ours),
        blocks(&theirs),
        "ours:\n{ours}\ngit:\n{theirs}"
    );
}

#[test]
fn a_revision_diff_is_what_git_prints() {
    let Some(git) = Git::new() else { return };
    let mock = Mock::start();
    let cache = tempfile::tempdir().unwrap();
    let wc = working_copy(&mock, cache.path(), &before());
    put(wc.path(), &after());
    leep(cache.path(), wc.path(), &["commit", "-m", "after"]);
    let ours = text(leep(cache.path(), wc.path(), &["diff", "@"]));
    let theirs = git_diff(&git, &before(), &after(), false);
    assert_eq!(
        blocks(&ours),
        blocks(&theirs),
        "ours:\n{ours}\ngit:\n{theirs}"
    );
    // `--json --patch` carries the same text beside the server's answer.
    let json = text(leep(
        cache.path(),
        wc.path(),
        &["--json", "diff", "--patch", "@"],
    ));
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["patch"].as_str().unwrap(), ours);
    assert!(v["entries"].is_array());
    let json = text(leep(cache.path(), wc.path(), &["--json", "diff", "@"]));
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(v.get("patch").is_none(), "only when asked: {json}");
}

/// With `--binary` the header lines are git's, ids in full; the binary
/// part itself may differ (git can write a delta, and zlib levels differ),
/// so it is checked by applying it.
#[test]
fn a_binary_diff_has_gits_headers() {
    let Some(git) = Git::new() else { return };
    let mock = Mock::start();
    let cache = tempfile::tempdir().unwrap();
    let wc = working_copy(&mock, cache.path(), &before());
    put(wc.path(), &after());
    let ours = text(leep(cache.path(), wc.path(), &["diff", "--binary"]));
    let theirs = git_diff(&git, &before(), &after(), true);
    let heads = |p: &str| -> Vec<String> {
        blocks(p)
            .iter()
            .map(|b| match b.find("GIT binary patch\n") {
                Some(i) => b[..i].to_string(),
                None => b.clone(),
            })
            .collect()
    };
    assert_eq!(
        heads(&ours),
        heads(&theirs),
        "ours:\n{ours}\ngit:\n{theirs}"
    );
    assert!(ours.contains("GIT binary patch\n"));
}

/// leep's patch, with and without `--binary`, applied by `git apply` to a
/// repository holding `before()`, and by `leep apply` to a working copy of
/// it: both end holding `after()`.
#[test]
fn git_apply_and_leep_apply_take_leeps_patch() {
    let Some(git) = Git::new() else { return };
    let want = {
        let r = git.repo(&before());
        put(r.path(), &after());
        git.tree_of(r.path())
    };
    for binary in [false, true] {
        let mock = Mock::start();
        let cache = tempfile::tempdir().unwrap();
        let wc = working_copy(&mock, cache.path(), &before());
        put(wc.path(), &after());
        let mut args = vec!["diff"];
        if binary {
            args.push("--binary");
        }
        let patch = text(leep(cache.path(), wc.path(), &args));
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), &patch).unwrap();
        let path = file.path().to_str().unwrap();

        let repo = git.repo(&before());
        if binary {
            git.run(repo.path(), &["apply", "--check", path]);
            git.run(repo.path(), &["apply", path]);
            assert_eq!(
                git.tree_of(repo.path()),
                want,
                "git apply --binary:\n{patch}"
            );
        } else {
            // Without --binary the binary files cannot travel; the rest
            // must apply. `git apply` refuses a whole patch with a binary
            // part it cannot take, so those blocks are left out.
            let text_only: String = split(&patch)
                .into_iter()
                .filter(|b| !b.contains("Binary files"))
                .collect();
            fs::write(file.path(), &text_only).unwrap();
            git.run(repo.path(), &["apply", "--check", path]);
            git.run(repo.path(), &["apply", path]);
        }

        let other = working_copy(&mock, cache.path(), &before());
        fs::write(file.path(), &patch).unwrap();
        if binary {
            leep(cache.path(), other.path(), &["apply", path]);
            let wanted = tempfile::tempdir().unwrap();
            put(wanted.path(), &after());
            assert_eq!(
                files_of(other.path()),
                files_of(wanted.path()),
                "leep apply --binary"
            );
        }
    }
}

/// leep's diff of the working copy from `before` to `after` is what git
/// prints, and `git apply` and `leep apply` both take it. The diff, or
/// `None` where git is missing.
fn same_as_git(before: &[Spec], after: &[Spec]) -> Option<String> {
    let git = Git::new()?;
    let mock = Mock::start();
    let cache = tempfile::tempdir().unwrap();
    let wc = working_copy(&mock, cache.path(), before);
    put(wc.path(), after);
    let ours = text(leep(cache.path(), wc.path(), &["diff"]));
    let theirs = git_diff(&git, before, after, false);
    assert_eq!(
        blocks(&ours),
        blocks(&theirs),
        "ours:\n{ours}\ngit:\n{theirs}"
    );

    let file = tempfile::NamedTempFile::new().unwrap();
    fs::write(file.path(), &ours).unwrap();
    let path = file.path().to_str().unwrap();
    let want = {
        let r = git.repo(after);
        git.tree_of(r.path())
    };
    let repo = git.repo(before);
    git.run(repo.path(), &["apply", "--check", path]);
    git.run(repo.path(), &["apply", path]);
    assert_eq!(git.tree_of(repo.path()), want, "git apply:\n{ours}");

    let other = working_copy(&mock, cache.path(), before);
    leep(cache.path(), other.path(), &["apply", path]);
    let wanted = tempfile::tempdir().unwrap();
    put(wanted.path(), after);
    assert_eq!(
        files_of(other.path()),
        files_of(wanted.path()),
        "leep apply"
    );
    Some(ours)
}

#[test]
fn carriage_returns_are_kept() {
    same_as_git(
        &[("crlf.txt", R, b"1 a\r\n2 b\r\n3 c\r\n")],
        &[("crlf.txt", R, b"1 a\r\n2 B\r\n3 c\r\n")],
    );
}

/// git's short escapes (`\a`, `\b`, `\t`, `\n`, `\v`, `\f`, `\r`, `\"`,
/// `\\`) and octal for other control characters.
#[test]
fn names_are_quoted_as_git_quotes_them() {
    let names = [
        "quo\"te.txt",
        "back\\slash.txt",
        "bell\x07.txt",
        "bs\x08.txt",
        "vt\x0b.txt",
        "ff\x0c.txt",
        "cr\r.txt",
        "nl\n.txt",
        "soh\x01.txt",
        "del\x7f.txt",
    ];
    let before: Vec<Spec> = names.iter().map(|n| (*n, R, &b"1 x\n"[..])).collect();
    let after: Vec<Spec> = names.iter().map(|n| (*n, R, &b"1 y\n"[..])).collect();
    let Some(ours) = same_as_git(&before, &after) else {
        return;
    };
    for line in [
        "diff --git \"a/bell\\a.txt\" \"b/bell\\a.txt\"\n",
        "--- \"a/bs\\b.txt\"\n",
        "+++ \"b/vt\\v.txt\"\n",
        "+++ \"b/ff\\f.txt\"\n",
        "+++ \"b/soh\\001.txt\"\n",
        "+++ \"b/del\\177.txt\"\n",
        "+++ \"b/quo\\\"te.txt\"\n",
        "+++ \"b/back\\\\slash.txt\"\n",
    ] {
        assert!(ours.contains(line), "{line:?} not in:\n{ours}");
    }
}

#[test]
fn a_file_becomes_a_folder_and_a_folder_a_file() {
    same_as_git(
        &[("thing", R, b"1 thing\n"), ("dir/a.txt", R, b"1 a\n")],
        &[("thing/inner.txt", R, b"1 inner\n"), ("dir", R, b"1 dir\n")],
    );
}

#[test]
fn two_files_swap_names() {
    same_as_git(
        &[
            ("left.txt", R, b"1 left\n2 left\n3 left\n"),
            ("right.txt", R, b"1 right\n2 right\n3 right\n"),
        ],
        &[
            ("left.txt", R, b"1 right\n2 right\n3 right\n"),
            ("right.txt", R, b"1 left\n2 left\n3 left\n"),
        ],
    );
}

#[test]
fn an_empty_file_changes_mode() {
    same_as_git(&[("empty", R, b"")], &[("empty", X, b"")]);
}

/// Every file under `dir` but `.git` and `.leep`: path, kind and bytes.
fn files_of(dir: &Path) -> Vec<(PathBuf, String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if name == ".git" || name == ".leep" {
                continue;
            }
            let md = fs::symlink_metadata(&p).unwrap();
            let rel = p.strip_prefix(dir).unwrap().to_path_buf();
            if md.is_dir() {
                todo.push(p);
            } else if md.file_type().is_symlink() {
                let t = fs::read_link(&p).unwrap();
                out.push((
                    rel,
                    "link".into(),
                    t.as_os_str().as_encoded_bytes().to_vec(),
                ));
            } else {
                let x = md.permissions().mode() & 0o111 != 0;
                out.push((
                    rel,
                    if x { "exec" } else { "file" }.into(),
                    fs::read(&p).unwrap(),
                ));
            }
        }
    }
    out.sort();
    out
}

/// An example of docs/CLI.md, "The diff format": its name, the files
/// before and after, and whether it is printed with `--binary`.
struct Example {
    name: &'static str,
    before: Vec<Spec>,
    after: Vec<Spec>,
    binary: bool,
}

fn examples() -> Vec<Example> {
    let ex = |name, before, after| Example {
        name,
        before,
        after,
        binary: false,
    };
    vec![
        ex(
            "edit",
            vec![
                ("notes.txt", R, b"one\ntwo\nthree\nfour\n"),
                ("end.txt", R, b"first\nlast"),
            ],
            vec![
                ("notes.txt", R, b"one\n2\nthree\nfour\n"),
                ("end.txt", R, b"first\nfinal"),
            ],
        ),
        ex(
            "add-delete",
            vec![("old.txt", R, b"old\n")],
            vec![
                ("hello.txt", R, b"hello\n"),
                ("run.sh", X, b"#!/bin/sh\necho hi\n"),
                ("empty.txt", R, b""),
            ],
        ),
        ex(
            "rename",
            vec![
                (
                    "guide.md",
                    R,
                    b"# Guide\n\nStep one.\nStep two.\nStep three.\n",
                ),
                ("logo.txt", R, b"(o)\n"),
            ],
            vec![
                (
                    "docs/guide.md",
                    R,
                    b"# Guide\n\nStep one.\nStep 2.\nStep three.\n",
                ),
                ("art/logo.txt", R, b"(o)\n"),
            ],
        ),
        ex(
            "mode",
            vec![("build.sh", R, b"make\n")],
            vec![("build.sh", X, b"make\n")],
        ),
        ex(
            "link",
            vec![("current", R, b"v2")],
            vec![("current", L, b"v2")],
        ),
        ex(
            "quoted",
            vec![("tab\there.txt", R, b"a\n"), ("my notes.txt", R, b"a\n")],
            vec![("tab\there.txt", R, b"b\n"), ("my notes.txt", R, b"b\n")],
        ),
        ex(
            "binary",
            vec![("icon.bin", R, b"\0\x01\x02")],
            vec![("icon.bin", R, b"\0\x01\x03")],
        ),
        Example {
            binary: true,
            ..ex(
                "binary-full",
                vec![("icon.bin", R, b"\0\x01\x02")],
                vec![("icon.bin", R, b"\0\x01\x03")],
            )
        },
    ]
}

/// The ```diff blocks of docs/CLI.md, each after a `<!-- diff-example
/// NAME -->` line, by name.
fn doc_examples() -> std::collections::BTreeMap<String, String> {
    let doc = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/CLI.md"))
        .unwrap();
    let mut out = std::collections::BTreeMap::new();
    let mut lines = doc.split_inclusive('\n');
    while let Some(line) = lines.next() {
        let Some(name) = line
            .trim_end()
            .strip_prefix("<!-- diff-example ")
            .and_then(|r| r.strip_suffix(" -->"))
        else {
            continue;
        };
        assert_eq!(lines.next(), Some("```diff\n"), "after {line}");
        let mut body = String::new();
        for l in lines.by_ref() {
            if l == "```\n" {
                break;
            }
            body.push_str(l);
        }
        assert!(
            out.insert(name.to_string(), body).is_none(),
            "two examples named {name}"
        );
    }
    out
}

/// The text of a patch without the base85 lines of its binary literals,
/// which hold zlib's output: the section says those bytes may change.
fn without_literal_data(patch: &str) -> String {
    let mut out = String::new();
    let mut in_literal = false;
    for line in patch.split_inclusive('\n') {
        if line.starts_with("literal ") || line.starts_with("delta ") {
            in_literal = true;
            out.push_str(line);
        } else if in_literal && line != "\n" {
            continue;
        } else {
            in_literal = false;
            out.push_str(line);
        }
    }
    out
}

/// Each example of the section is what `leep diff` prints for it, byte
/// for byte (bar the zlib data); `git apply --check` and `leep apply` take
/// it, except the binary example without `--binary`, which both refuse.
#[test]
fn the_diff_format_section_shows_what_leep_prints() {
    let doc = doc_examples();
    let names: Vec<&str> = examples().iter().map(|e| e.name).collect();
    assert_eq!(
        doc.keys().map(String::as_str).collect::<Vec<_>>(),
        {
            let mut n = names.clone();
            n.sort();
            n
        },
        "docs/CLI.md has these examples"
    );
    let git = Git::new();
    let mut wrong = Vec::new();
    for e in examples() {
        let mock = Mock::start();
        let cache = tempfile::tempdir().unwrap();
        let wc = working_copy(&mock, cache.path(), &e.before);
        put(wc.path(), &e.after);
        let mut args = vec!["diff"];
        if e.binary {
            args.push("--binary");
        }
        let ours = text(leep(cache.path(), wc.path(), &args));
        if without_literal_data(&ours) != without_literal_data(&doc[e.name]) {
            wrong.push(format!(
                "<!-- diff-example {} -->\n```diff\n{ours}```\n",
                e.name
            ));
            continue;
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), &doc[e.name]).unwrap();
        let path = file.path().to_str().unwrap();
        let takes = e.name != "binary";

        let other = working_copy(&mock, cache.path(), &e.before);
        let applied = leep_status(cache.path(), other.path(), &["apply", path]);
        assert_eq!(applied, takes, "leep apply of example {}", e.name);
        if takes {
            let wanted = tempfile::tempdir().unwrap();
            put(wanted.path(), &e.after);
            assert_eq!(
                files_of(other.path()),
                files_of(wanted.path()),
                "leep apply of example {}",
                e.name
            );
        }
        if let Some(git) = &git {
            let repo = git.repo(&e.before);
            let ok = git.ok(repo.path(), &["apply", "--check", path]);
            assert_eq!(ok, takes, "git apply --check of example {}", e.name);
        }
    }
    assert!(
        wrong.is_empty(),
        "docs/CLI.md differs from what leep prints; leep prints:\n{}",
        wrong.join("\n")
    );
}

/// Whether `leep ARGS` succeeds.
fn leep_status(cache: &Path, dir: &Path, args: &[&str]) -> bool {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.current_dir(dir)
        .env("LEEP_CACHE_DIR", cache)
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap()
        .status
        .success()
}

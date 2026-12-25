//! `leep diff --functions` (ADR 0143), by running the `leep` binary against
//! the in-memory mock server: the items each changed file's lines fall in,
//! as text, with `--stat`, and as `--json` beside the patch.

mod common;

use std::process::{Command, Output};

use common::Mock;
use leep_core::{ChangesetId, FileKind};
use serde_json::Value;

const REG: FileKind = FileKind::Regular;

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

const LIB_OLD: &str = "\
/// First.
fn a() {
    let x = 1;
}

fn b() -> u8 {
    1
}

struct S {
    f: u8,
}

impl S {
    fn m(&self) -> u8 {
        self.f
    }
}

#[cfg(unix)]
fn twin() {}

#[cfg(not(unix))]
fn twin() {}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {}
}
";

/// `a` deleted, `b` and `S::m` changed, `c` added, the field of `S`
/// changed, the `unix` twin changed, and a `use` line added above all.
const LIB_NEW: &str = "\
use std::fmt;

fn b() -> u8 {
    2
}

/// New.
fn c() {}

struct S {
    f: u16,
}

impl S {
    fn m(&self) -> u16 {
        self.f
    }
}

#[cfg(unix)]
fn twin() {
    println!(\"unix\");
}

#[cfg(not(unix))]
fn twin() {}

#[cfg(test)]
mod tests {
    #[test]
    fn t() {}
}
";

struct Env {
    mock: Mock,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
    base: ChangesetId,
    head: ChangesetId,
}

impl Env {
    fn new() -> Env {
        let mock = Mock::start();
        let base = mock.seed(
            None,
            &[
                ("src/lib.rs", LIB_OLD, REG),
                ("src/old.rs", "fn moved() {\n    1;\n}\n", REG),
                ("src/gone.rs", "fn gone() {}\n", REG),
                ("README.md", "# Hi\n", REG),
            ],
            &[],
        );
        let head = mock.seed(
            Some(base),
            &[
                ("src/lib.rs", LIB_NEW, REG),
                ("src/new_name.rs", "fn moved() {\n    2;\n}\n", REG),
                ("src/fresh.rs", "fn fresh() {}\n", REG),
                ("README.md", "# Hello\n", REG),
            ],
            &["src/old.rs", "src/gone.rs"],
        );
        let env = Env {
            mock,
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
            base,
            head,
        };
        let out = env.run(&["init", "."]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        env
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
            .env("LEEP_SERVER", &self.mock.url)
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(&[&["--json"][..], args].concat());
        assert!(out.status.success(), "{}", text(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn range(&self) -> (String, String) {
        (self.base.to_string(), self.head.to_string())
    }
}

#[test]
fn the_items_of_a_change_as_text() {
    let env = Env::new();
    let (a, b) = env.range();
    let out = env.run(&["diff", "--functions", &a, &b]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let lib = "\
src/lib.rs
    deleted  fn a
    changed  fn b
    added    fn c
    changed  struct S
    changed  impl S > fn m
    changed  fn twin (old lines 20-21)
    changed  fn twin (lines 20-23)
    outside  (changed lines in no item)
";
    assert!(stdout.contains(lib), "{stdout}");
    assert!(
        stdout.contains("README.md\n    unknown  (no finder for this kind of file)\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("src/fresh.rs (new file)\n    added    fn fresh\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("src/gone.rs (deleted)\n    deleted  fn gone\n"),
        "{stdout}"
    );
    // The old side of a rename is read under its old path.
    assert!(
        stdout.contains("src/new_name.rs (renamed from src/old.rs)\n    changed  fn moved\n"),
        "{stdout}"
    );
    // The changed `twin` once per side; the other, unchanged, not at all.
    assert_eq!(stdout.matches("fn twin").count(), 2, "{stdout}");
}

/// `--json --functions --patch`: each hunk's numbers are its `@@` line in
/// the patch, and its items index the file's list.
#[test]
fn the_json_matches_the_patch_hunk_for_hunk() {
    let env = Env::new();
    let (a, b) = env.range();
    let v = env.json(&["diff", "--functions", "--patch", &a, &b]);
    let patch = v["patch"].as_str().unwrap();
    let files = v["functions"].as_array().unwrap();
    let lib = files.iter().find(|f| f["path"] == "src/lib.rs").unwrap();
    assert_eq!(lib["file"], "changed");
    assert!(lib["unknown"].is_null());
    assert_eq!(lib["outside"], true);
    let items = lib["items"].as_array().unwrap();
    let names: Vec<(&str, &str)> = items
        .iter()
        .map(|i| (i["item"].as_str().unwrap(), i["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        names,
        [
            ("fn a", "deleted"),
            ("fn b", "changed"),
            ("fn c", "added"),
            ("struct S", "changed"),
            ("impl S > fn m", "changed"),
            ("fn twin", "changed"),
            ("fn twin", "changed"),
        ]
    );
    let b_item = &items[1];
    assert_eq!(b_item["kind"], "fn");
    assert_eq!(b_item["old"], serde_json::json!([6, 8]));
    assert_eq!(b_item["new"], serde_json::json!([3, 5]));
    assert_eq!(items[5]["repeated"], true);
    assert_eq!(items[5]["old"], serde_json::json!([20, 21]));
    assert_eq!(items[5]["new"], Value::Null, "never paired across sides");
    assert_eq!(items[6]["old"], Value::Null);
    assert_eq!(items[6]["new"], serde_json::json!([20, 23]));

    // The lib.rs block's @@ lines, in order.
    let block = patch
        .split("diff --git ")
        .find(|b| b.starts_with("a/src/lib.rs "))
        .unwrap();
    let printed: Vec<&str> = block.lines().filter(|l| l.starts_with("@@ ")).collect();
    let hunks = lib["hunks"].as_array().unwrap();
    assert_eq!(hunks.len(), printed.len());
    for (h, line) in hunks.iter().zip(&printed) {
        let side = |s: &Value, l: &Value| match l.as_u64().unwrap() {
            1 => format!("{s}"),
            l => format!("{s},{l}"),
        };
        let made = format!(
            "@@ -{} +{} @@",
            side(&h["old_start"], &h["old_lines"]),
            side(&h["new_start"], &h["new_lines"])
        );
        assert_eq!(&made, line);
        for i in h["items"].as_array().unwrap() {
            assert!((i.as_u64().unwrap() as usize) < items.len());
        }
    }

    let readme = files.iter().find(|f| f["path"] == "README.md").unwrap();
    assert_eq!(readme["unknown"], "no finder for this kind of file");
    assert!(readme["items"].is_null() && readme["hunks"].is_null());
    let renamed = files
        .iter()
        .find(|f| f["path"] == "src/new_name.rs")
        .unwrap();
    assert_eq!(
        (&renamed["file"], &renamed["from"]),
        (&Value::from("renamed"), &Value::from("src/old.rs"))
    );
}

/// `--stat --functions` puts each file's items under its stat line, and
/// with `--json` beside the stat.
#[test]
fn stat_and_functions_combine() {
    let env = Env::new();
    let (a, b) = env.range();
    let out = env.run(&["diff", "--stat", "--functions", &a, &b]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let lines: Vec<&str> = stdout.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.starts_with(" README.md"))
        .unwrap();
    assert_eq!(
        lines[at + 1],
        "    unknown  (no finder for this kind of file)"
    );
    let lib = lines
        .iter()
        .position(|l| l.starts_with(" src/lib.rs"))
        .unwrap();
    assert_eq!(lines[lib + 1], "    deleted  fn a");
    assert!(lines.last().unwrap().contains("files changed"), "{stdout}");

    let v = env.json(&["diff", "--stat", "--functions", &a, &b]);
    assert!(v["files_changed"].as_u64().unwrap() >= 5, "{v}");
    assert!(v["functions"].as_array().unwrap().len() >= 5, "{v}");
}

/// Files that cannot be read safely, or at all, say why and leave the
/// exit code alone.
#[test]
fn unknown_files_say_why_and_exit_zero() {
    let env = Env::new();
    let deep = format!(
        "fn f() {{ let x = {}1{}; }}\n",
        "(".repeat(5000),
        ")".repeat(5000)
    );
    let chain = format!("fn f() {{ if a {{}}{} }}\n", " else if a {}".repeat(5000));
    // Nesting a comma does not end: closure parameters and generics.
    let closures = format!("fn f() {{ {}0; }}\n", "|a,b|".repeat(150_000));
    let generics = format!(
        "type T = {}u8{};\n",
        "A<u8,".repeat(100_000),
        ",u8>".repeat(100_000)
    );
    let head = env.mock.seed(
        Some(env.head),
        &[
            ("src/deep.rs", &deep, REG),
            ("src/chain.rs", &chain, REG),
            ("src/closures.rs", &closures, REG),
            ("src/generics.rs", &generics, REG),
            ("src/broken.rs", "fn f( {\n", REG),
        ],
        &[],
    );
    let out = env.run(&["diff", "--functions", &head.to_string()]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        stdout.contains("src/deep.rs (new file)\n    unknown  (too deeply nested)\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("src/chain.rs (new file)\n    unknown  (too deeply nested)\n"),
        "{stdout}"
    );
    for path in ["src/closures.rs", "src/generics.rs"] {
        assert!(
            stdout.contains(&format!(
                "{path} (new file)\n    unknown  (too deeply nested)\n"
            )),
            "{stdout}"
        );
    }
    assert!(
        stdout.contains("src/broken.rs (new file)\n    unknown  (does not parse)\n"),
        "{stdout}"
    );
}

/// The working copy's uncommitted change, as text and JSON.
#[test]
fn the_working_copy_lists_its_items() {
    let env = Env::new();
    let wc = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(wc.path())
            .env("LEEP_CACHE_DIR", env.cache.path())
            .env("LEEP_SERVER", &env.mock.url)
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    };
    assert!(run(&["init", "."]).status.success());
    let lib = wc.path().join("src/lib.rs");
    let body = std::fs::read_to_string(&lib)
        .unwrap()
        .replace("    2\n", "    3\n");
    std::fs::write(&lib, body).unwrap();
    let out = run(&["diff", "--functions"]);
    assert_eq!(
        text(&out.stdout),
        "src/lib.rs\n    changed  fn b\n",
        "{}",
        text(&out.stderr)
    );
    let out = run(&["--json", "diff", "--functions"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["diff"].as_str().unwrap().contains("+    3"));
    assert_eq!(v["functions"][0]["items"][0]["item"], "fn b");
}

/// A file of many small items on both sides, and a hunk touching a
/// thousand of them: each answered once, in order, without a scan per
/// line.
#[test]
fn many_small_items_on_both_sides() {
    let env = Env::new();
    let n = 60_000;
    let old: String = (0..n).map(|i| format!("fn f{i}() {{}}\n")).collect();
    let changed =
        |i: usize| i == 10 || i == 59_999 || (30_000..32_000).contains(&i) && i.is_multiple_of(2);
    let new: String = (0..n)
        .map(|i| match changed(i) {
            true => format!("fn f{i}() {{ 1 }}\n"),
            false => format!("fn f{i}() {{}}\n"),
        })
        .collect();
    let a = env
        .mock
        .seed(Some(env.head), &[("src/big.rs", &old, REG)], &[]);
    let b = env.mock.seed(Some(a), &[("src/big.rs", &new, REG)], &[]);
    let started = std::time::Instant::now();
    let out = env.run(&["diff", "--functions", &a.to_string(), &b.to_string()]);
    eprintln!("many_small_items_on_both_sides: {:?}", started.elapsed());
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let want: String = std::iter::once("src/big.rs\n".to_string())
        .chain(
            (0..n)
                .filter(|&i| changed(i))
                .map(|i| format!("    changed  fn f{i}\n")),
        )
        .collect();
    assert_eq!(text(&out.stdout), want);
}

/// Without `--json` the items replace the patch, so asking for both is
/// refused rather than dropping one without a word.
#[test]
fn a_patch_with_functions_needs_json() {
    let env = Env::new();
    let out = env.run(&["diff", "-p", "--functions", &env.head.to_string()]);
    assert_ne!(out.status.code(), Some(0));
    assert!(
        text(&out.stderr).contains("add --json"),
        "{}",
        text(&out.stderr)
    );
}

/// A link named like Rust is not read as Rust; a file whose bytes did not
/// change (a mode change, an exact rename) has no items and is not
/// unknown, whatever its language.
#[test]
fn links_and_unchanged_content() {
    let env = Env::new();
    let (link, exe) = (FileKind::Symlink, FileKind::Executable);
    let a = env.mock.seed(
        Some(env.head),
        &[
            ("src/link.rs", "target.rs", link),
            ("src/mode.rs", "fn m() {}\n", REG),
            ("notes/mode.md", "x\n", REG),
            ("src/moved.rs", "fn moved() {}\n", REG),
            ("notes/moved.md", "y\n", REG),
        ],
        &[],
    );
    let b = env.mock.seed(
        Some(a),
        &[
            ("src/link.rs", "other.rs", link),
            ("src/mode.rs", "fn m() {}\n", exe),
            ("notes/mode.md", "x\n", exe),
            ("src/elsewhere.rs", "fn moved() {}\n", REG),
            ("notes/elsewhere.md", "y\n", REG),
        ],
        &["src/moved.rs", "notes/moved.md"],
    );
    let (a, b) = (a.to_string(), b.to_string());
    let out = env.run(&["diff", "--functions", &a, &b]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        stdout.contains("src/link.rs\n    unknown  (a symlink)\n"),
        "{stdout}"
    );
    for file in [
        "src/mode.rs\n",
        "notes/mode.md\n",
        "src/elsewhere.rs (renamed from src/moved.rs)\n",
        "notes/elsewhere.md (renamed from notes/moved.md)\n",
    ] {
        let at = stdout
            .find(file)
            .unwrap_or_else(|| panic!("{file}: {stdout}"));
        let after = &stdout[at + file.len()..];
        assert!(!after.starts_with("    "), "nothing under {file}: {stdout}");
    }
    let out = env.run(&["--json", "diff", "--functions", &a, &b]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let files = v["functions"].as_array().unwrap();
    let mode = files.iter().find(|f| f["path"] == "notes/mode.md").unwrap();
    assert_eq!(mode["unknown"], Value::Null, "{mode}");
    assert_eq!(mode["items"], serde_json::json!([]));
    assert_eq!(mode["hunks"], serde_json::json!([]));
}

/// `--binary` changes only the patch, which the items replace.
#[test]
fn binary_with_functions_needs_the_patch() {
    let env = Env::new();
    let out = env.run(&["diff", "--binary", "--functions", &env.head.to_string()]);
    assert_ne!(out.status.code(), Some(0));
    assert!(
        text(&out.stderr).contains("--json --patch"),
        "{}",
        text(&out.stderr)
    );
}

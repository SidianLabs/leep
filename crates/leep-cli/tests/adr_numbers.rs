//! ADR numbers are unique (`scripts/check-adr-numbers.sh`). Two changes that
//! each add "the next ADR" touch different paths, so land never sees them
//! clash. Not about the CLI: this crate's tests are simply where `cargo test
//! --workspace` (and so CI, on every platform) picks the check up.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The rules the script applies to one tree, for platforms without bash:
/// `(file name, first line)` pairs in, problems out.
fn problems(adrs: &[(&str, &str)]) -> Vec<String> {
    let mut out = Vec::new();
    let mut by_number: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, first) in adrs {
        if *name == "README.md" {
            continue;
        }
        let title = name.get(5..).and_then(|t| t.strip_suffix(".md"));
        let ok = name.len() > 8
            && name.as_bytes()[..4].iter().all(u8::is_ascii_digit)
            && name.as_bytes()[4] == b'-'
            && title.is_some_and(|t| {
                t.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                    && t.chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            });
        if !ok {
            out.push(format!(
                "{name}: name must be NNNN-<lowercase-kebab-title>.md"
            ));
            continue;
        }
        let n = &name[..4];
        let heading = format!("# {n}. ");
        if !(first.starts_with(&heading) && first.len() > heading.len()) {
            out.push(format!("{name}: first line must be '# {n}. Title'"));
        }
        by_number.entry(n).or_default().push(name);
    }
    for (n, names) in by_number {
        if names.len() > 1 {
            out.push(format!("ADR {n} is used more than once: {names:?}"));
        }
    }
    out
}

#[test]
fn the_repositorys_adr_numbers_are_unique() {
    let mut adrs = Vec::new();
    for e in fs::read_dir(repo().join("docs/adr")).unwrap() {
        let e = e.unwrap();
        if !e.file_type().unwrap().is_file() {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        let first = fs::read_to_string(e.path())
            .unwrap()
            .lines()
            .next()
            .unwrap_or("")
            .to_owned();
        adrs.push((name, first));
    }
    let adrs: Vec<(&str, &str)> = adrs.iter().map(|(a, b)| (&a[..], &b[..])).collect();
    let p = problems(&adrs);
    assert!(
        p.is_empty(),
        "{p:#?}\nrenumber the newer ADR to the next free number \
         (`scripts/check-adr-numbers.sh --refs leep-main` names it) and fix the links to it"
    );
}

#[test]
fn the_rules_catch_what_the_script_catches() {
    let good = [
        ("README.md", "# Architecture decision records"),
        ("0001-a.md", "# 0001. A"),
        ("0002-b-2.md", "# 0002. B"),
    ];
    assert!(problems(&good).is_empty());
    for bad in [
        &[("0001-a.md", "# 0001. A"), ("0001-b.md", "# 0001. B")][..],
        &[("0001-A.md", "# 0001. A")],
        &[("001-a.md", "# 001. A")],
        &[("0001_a.md", "# 0001. A")],
        &[("0001-.md", "# 0001. A")],
        &[("0001-a.txt", "# 0001. A")],
        &[("0001-a.md", "# 0002. A")],
        &[("0001-a.md", "# 0001. ")],
        &[("0001-a.md", "")],
    ] {
        assert!(!problems(bad).is_empty(), "{bad:?}");
    }
}

#[cfg(unix)]
mod script {
    use std::process::{Command, Output};

    use super::*;

    /// A copy of the script in a scratch repository with two good ADRs.
    fn scratch() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("scripts")).unwrap();
        fs::create_dir_all(t.path().join("docs/adr")).unwrap();
        fs::copy(
            repo().join("scripts/check-adr-numbers.sh"),
            t.path().join("scripts/check-adr-numbers.sh"),
        )
        .unwrap();
        let adr = t.path().join("docs/adr");
        fs::write(adr.join("README.md"), "# ADRs\n").unwrap();
        fs::write(adr.join("0001-first.md"), "# 0001. First\n").unwrap();
        fs::write(adr.join("0002-second.md"), "# 0002. Second\n").unwrap();
        t
    }

    fn run(t: &Path, args: &[&str]) -> Output {
        Command::new("bash")
            .arg(t.join("scripts/check-adr-numbers.sh"))
            .args(args)
            .output()
            .unwrap()
    }

    #[test]
    fn unique_numbers_pass() {
        let t = scratch();
        let o = run(t.path(), &[]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(
            String::from_utf8_lossy(&o.stdout),
            "ok: 2 ADRs, numbers unique\n"
        );
    }

    #[test]
    fn a_number_used_twice_fails_naming_both_files() {
        let t = scratch();
        fs::write(t.path().join("docs/adr/0002-other.md"), "# 0002. Other\n").unwrap();
        let o = run(t.path(), &[]);
        assert_eq!(o.status.code(), Some(1));
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.contains("ADR 0002 is used more than once: 0002-other.md 0002-second.md"),
            "{err}"
        );
    }

    #[test]
    fn a_bad_name_or_heading_fails() {
        let t = scratch();
        let adr = t.path().join("docs/adr");
        fs::write(adr.join("0003-Third.md"), "# 0003. Third\n").unwrap();
        fs::write(adr.join("0004-fourth.md"), "# 0005. Fourth\n").unwrap();
        let o = run(t.path(), &[]);
        assert_eq!(o.status.code(), Some(1));
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.contains("docs/adr/0003-Third.md: name must be"),
            "{err}"
        );
        assert!(
            err.contains("docs/adr/0004-fourth.md: first line must be '# 0004. Title'"),
            "{err}"
        );
    }

    #[test]
    fn bad_usage_exits_2() {
        let t = scratch();
        for args in [&["--bogus"][..], &["--refs"], &["--refs", "a", "b"]] {
            assert_eq!(run(t.path(), args).status.code(), Some(2), "{args:?}");
        }
    }

    /// The repository's own ADRs pass the script too.
    #[test]
    fn the_script_accepts_the_repositorys_adrs() {
        let o = Command::new("bash")
            .arg(repo().join("scripts/check-adr-numbers.sh"))
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }
}

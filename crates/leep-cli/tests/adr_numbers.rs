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
         (`scripts/check-adr-numbers.sh --refs main` names it) and fix the links to it"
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
        fs::write(adr.join("0001-first.md"), "# 0001. First\n\nText.\n").unwrap();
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

    /// A stand-in `leep` for `--refs`: the working copy targets
    /// `review/mine`; `review/a&b` adds 0002 under another name (unless
    /// `FAKE_NO_CLASH` is set, which hides that ref); `review/c` and
    /// `review/d` both add 0005, and `review/d` also adds this tree's own
    /// 0002; `review/e` cannot be diffed; `review/mine`'s own 0001 is skipped.
    /// `review/merged` is in main's history; `review/squashed` is not, but its
    /// 0002 is this tree's 0001 renumbered. `review/draft` (hidden with
    /// `review/a&b`) has the same title as that and other text.
    const FAKE_LEEP: &str = r#"#!/usr/bin/env bash
add() { printf '{"path":"%s","old":null,"new":{"path":"%s"}}' "$1" "$1"; }
case "$*" in
  "--json status") echo '{"target_ref":"review/mine"}' ;;
  "--json refs")
    if [ -n "${FAKE_NO_CLASH:-}" ]; then ab=""; else ab='"review/a&b":"x","review/draft":"x",'; fi
    echo "{\"refs\":{\"main\":\"x\",$ab\"review/mine\":\"x\",\"review/c\":\"x\",\"review/d\":\"x\",\"review/e\":\"x\",\"review/merged\":\"m\",\"review/squashed\":\"x\",\"tags/v1\":\"x\"}}" ;;
  "--json diff @ main") echo "{\"entries\":[$(add docs/adr/${FAKE_BASE_ADDS:-0002-second}.md)]}" ;;
  "--json log --oneline -n 1000000 main") echo '{"entries":[{"id":"h"},{"id":"m"}]}' ;;
  "--json diff main review/merged") echo "{\"entries\":[$(add docs/adr/0002-merged.md)]}" ;;
  "--json diff main review/squashed"|"--json diff main review/draft") echo "{\"entries\":[$(add docs/adr/0002-first.md)]}" ;;
  "cat review/squashed docs/adr/0002-first.md") printf '# 0002. First\n\nText.\n' ;;
  "cat review/draft docs/adr/0002-first.md") printf '# 0002. First\n\nOther text.\n' ;;
  "--json diff main review/a&b") echo "{\"entries\":[$(add docs/adr/0002-other.md)]}" ;;
  "--json diff main review/c")
    echo "{\"entries\":[$(add docs/adr/0005-c.md),$(add src/x.rs),{\"path\":\"docs/adr/0001-first.md\",\"old\":{},\"new\":{\"path\":\"docs/adr/0001-first.md\"}}]}" ;;
  "--json diff main review/d") echo "{\"entries\":[$(add docs/adr/0005-d.md),$(add docs/adr/0002-second.md)]}" ;;
  "--json diff main review/mine") echo "{\"entries\":[$(add docs/adr/0001-zzz.md)]}" ;;
  "--json diff main review/e") echo "leep: server: unavailable" >&2; exit 3 ;;
  *) echo "fake leep: unexpected: $*" >&2; exit 9 ;;
esac
"#;

    fn run_refs(t: &Path, no_clash: bool) -> Option<Output> {
        let env: &[_] = if no_clash {
            &[("FAKE_NO_CLASH", "1")]
        } else {
            &[]
        };
        run_with_fake(t, &["--refs", "main"], env)
    }

    fn run_with_fake(t: &Path, args: &[&str], env: &[(&str, &str)]) -> Option<Output> {
        if Command::new("jq").arg("--version").output().is_err() {
            eprintln!("skipped: --refs needs jq");
            return None;
        }
        let bin = t.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let leep = bin.join("leep");
        fs::write(&leep, FAKE_LEEP).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&leep, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let mut c = Command::new("bash");
        c.arg(t.join("scripts/check-adr-numbers.sh"))
            .args(args)
            .env("PATH", path)
            .envs(env.iter().copied());
        Some(c.output().unwrap())
    }

    #[test]
    fn refs_mode_fails_on_another_refs_adr_with_this_trees_number() {
        let t = scratch();
        let Some(o) = run_refs(t.path(), false) else {
            return;
        };
        let (out, err) = (
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr),
        );
        assert_eq!(o.status.code(), Some(1), "{out}{err}");
        assert!(
            err.contains(
                "error: ADR 0002: this tree has docs/adr/0002-second.md, and review/a&b adds \
                 docs/adr/0002-other.md; whichever lands on main second must renumber"
            ),
            "{err}"
        );
        assert!(
            err.contains(
                "warning: ADR 0005 is added by more than one other ref: \
                 review/c:0005-c.md review/d:0005-d.md"
            ),
            "{err}"
        );
        assert!(
            err.contains("warning: could not diff main review/e; skipped"),
            "{err}"
        );
        // The working copy's own ref, modified ADRs and ADRs this tree already
        // has are not clashes.
        assert!(
            !err.contains("review/mine") && !err.contains("0001"),
            "{err}"
        );
        // Landed under another number is no clash; a draft that only shares
        // the title is one.
        assert!(
            !err.contains("review/merged") && !err.contains("review/squashed adds"),
            "{err}"
        );
        assert!(
            err.contains("and review/draft adds docs/adr/0002-first.md"),
            "{err}"
        );
        assert_eq!(err.matches("error:").count(), 2, "{err}");
        assert_eq!(out, "next free ADR number: 0006\n");
    }

    #[test]
    fn refs_mode_passes_and_names_the_next_free_number() {
        let t = scratch();
        let Some(o) = run_refs(t.path(), true) else {
            return;
        };
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(
            out,
            "ok: 2 ADRs, numbers unique, none clashing with the ADRs 3 review ref(s) add over main\n\
             next free ADR number: 0006\n"
        );
    }

    /// `--next` prints the number alone, clashes or not, and counts an ADR
    /// that landed on main since this tree was synced.
    #[test]
    fn next_prints_only_the_next_free_number() {
        let t = scratch();
        for (env, want) in [
            (&[][..], "0006\n"),
            (
                &[("FAKE_NO_CLASH", "1"), ("FAKE_BASE_ADDS", "0007-new")],
                "0008\n",
            ),
        ] {
            let Some(o) = run_with_fake(t.path(), &["--next"], env) else {
                return;
            };
            assert!(o.status.success(), "{o:?}");
            assert_eq!(String::from_utf8_lossy(&o.stdout), want);
            assert_eq!(String::from_utf8_lossy(&o.stderr), "");
        }
        // No number to print: say why and fail.
        fs::write(t.path().join("docs/adr/0002-third.md"), "# 0002. Third\n").unwrap();
        let o = run_with_fake(t.path(), &["--next"], &[]).unwrap();
        assert_eq!(o.status.code(), Some(1), "{o:?}");
        assert!(String::from_utf8_lossy(&o.stderr).contains("0002"), "{o:?}");
    }

    #[test]
    fn refs_mode_fails_on_a_number_main_took_since_the_last_sync() {
        let t = scratch();
        let env = [("FAKE_NO_CLASH", "1"), ("FAKE_BASE_ADDS", "0002-landed")];
        let Some(o) = run_with_fake(t.path(), &["--refs", "main"], &env) else {
            return;
        };
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{err}");
        assert!(
            err.contains("0002-second.md, and main adds docs/adr/0002-landed.md"),
            "{err}"
        );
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

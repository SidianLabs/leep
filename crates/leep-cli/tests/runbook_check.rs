//! `scripts/check-runbooks.sh` fails on each kind of drift between the alert
//! rules and docs/RUNBOOKS.md. Not about the CLI: this crate's tests are where
//! `cargo test --workspace` picks the check scripts up (see adr_numbers.rs).
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const RULES: &str = "deploy/prometheus/leep-alerts.yml";
const RB: &str = "docs/RUNBOOKS.md";

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A scratch tree with copies of the script and every file it reads.
fn scratch() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    for d in ["scripts", "docs", "deploy/prometheus"] {
        fs::create_dir_all(t.path().join(d)).unwrap();
    }
    let mut files = vec![
        "scripts/check-runbooks.sh".to_owned(),
        "README.md".to_owned(),
        "CONTRIBUTING.md".to_owned(),
        RULES.to_owned(),
        "deploy/prometheus/leep-alerts.test.yml".to_owned(),
    ];
    for e in fs::read_dir(repo().join("docs")).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        if e.file_type().unwrap().is_file() && name.ends_with(".md") {
            files.push(format!("docs/{name}"));
        }
    }
    for f in files {
        fs::copy(repo().join(&f), t.path().join(&f)).unwrap();
    }
    t
}

/// Runs the script on `t`, returning (exit code, stderr).
fn run(t: &Path) -> (Option<i32>, String) {
    let o = Command::new("bash")
        .arg(t.join("scripts/check-runbooks.sh"))
        .output()
        .unwrap();
    (
        o.status.code(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// Rewrites `file` in `t` by replacing `from` (which must be there) with `to`.
fn edit(t: &Path, file: &str, from: &str, to: &str) {
    let p = t.join(file);
    let s = fs::read_to_string(&p).unwrap();
    assert!(s.contains(from), "{from:?} is not in {file}");
    fs::write(&p, s.replacen(from, to, 1)).unwrap();
}

fn fails_with(t: &Path, want: &str) {
    let (code, err) = run(t);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains(want), "wanted {want:?} in:\n{err}");
}

const ROW: &str = "| [LeepLandExhausted](#leeplandexhausted) | ticket |";

#[test]
fn the_real_files_pass() {
    let (code, err) = run(&repo());
    assert_eq!(code, Some(0), "{err}");
    let t = scratch();
    let (code, err) = run(t.path());
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn no_alert_lines_fail() {
    let t = scratch();
    let p = t.path().join(RULES);
    let s = fs::read_to_string(&p)
        .unwrap()
        .replace("- alert:", "- record:");
    fs::write(&p, s).unwrap();
    fails_with(
        t.path(),
        "found no '- alert: <Name>' lines in deploy/prometheus/leep-alerts.yml",
    );
}

#[test]
fn no_sections_fail() {
    let t = scratch();
    let p = t.path().join(RB);
    let s = fs::read_to_string(&p)
        .unwrap()
        .replace("\n## Leep", "\n### Leep");
    fs::write(&p, s).unwrap();
    fails_with(
        t.path(),
        "found no '## Leep<Name>' sections in docs/RUNBOOKS.md",
    );
}

#[test]
fn a_missing_row_fails() {
    let t = scratch();
    let row = format!("{ROW} a land lost the ref compare-and-swap on all 32 attempts |\n");
    edit(t.path(), RB, &row, "");
    fails_with(
        t.path(),
        "alert LeepLandExhausted in deploy/prometheus/leep-alerts.yml has no row in the alert index",
    );
}

#[test]
fn a_doubled_row_fails() {
    let t = scratch();
    edit(t.path(), RB, ROW, &format!("{ROW} again |\n{ROW}"));
    fails_with(
        t.path(),
        "alert LeepLandExhausted has 2 rows in the alert index",
    );
}

#[test]
fn a_row_for_no_alert_fails() {
    let t = scratch();
    edit(
        t.path(),
        RB,
        ROW,
        &format!("| [LeepNoSuch](#leepnosuch) | page | never |\n{ROW}"),
    );
    fails_with(
        t.path(),
        "alert index row LeepNoSuch in docs/RUNBOOKS.md names no alert in deploy/prometheus/leep-alerts.yml",
    );
}

#[test]
fn a_row_that_is_not_a_link_fails() {
    let t = scratch();
    edit(
        t.path(),
        RB,
        ROW,
        &format!("| LeepGone | page | never |\n{ROW}"),
    );
    fails_with(
        t.path(),
        "alert index row 'LeepGone' in docs/RUNBOOKS.md is not '[AlertName](#alertname)'",
    );
}

#[test]
fn a_wrong_link_fails() {
    let t = scratch();
    edit(
        t.path(),
        RB,
        ROW,
        "| [LeepLandExhausted](#leeplandbatchdeadline) | ticket |",
    );
    fails_with(
        t.path(),
        "alert index row LeepLandExhausted in docs/RUNBOOKS.md links to #leeplandbatchdeadline, not #leeplandexhausted",
    );
}

#[test]
fn a_wrong_severity_fails() {
    let t = scratch();
    edit(
        t.path(),
        RB,
        ROW,
        "| [LeepLandExhausted](#leeplandexhausted) | page |",
    );
    fails_with(
        t.path(),
        "alert index row LeepLandExhausted in docs/RUNBOOKS.md says 'page', but its rule's severity is 'ticket'",
    );
}

#[test]
fn a_rule_without_a_severity_fails() {
    let t = scratch();
    let rules = fs::read_to_string(t.path().join(RULES)).unwrap();
    let at = rules.find("- alert: LeepLandExhausted").unwrap();
    let label = at + rules[at..].find("{severity: ticket}").unwrap();
    let s = format!(
        "{}{{team: leep}}{}",
        &rules[..label],
        &rules[label + "{severity: ticket}".len()..]
    );
    fs::write(t.path().join(RULES), s).unwrap();
    fails_with(
        t.path(),
        "alert LeepLandExhausted in deploy/prometheus/leep-alerts.yml has no severity label",
    );
}

#[test]
fn no_index_fails() {
    let t = scratch();
    edit(t.path(), RB, "## Alert index\n", "## Alerts\n");
    fails_with(t.path(), "docs/RUNBOOKS.md has no '## Alert index' section");
}

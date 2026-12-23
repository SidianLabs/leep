//! The e2e harness itself: with `LEEP_E2E_BIN_DIR`, every binary the tests
//! run is checked for at the first use and all the missing ones are named,
//! so a run never stops part way for one nobody built.

mod common;

use std::path::Path;

use common::*;

#[test]
fn a_bin_dir_missing_binaries_names_them_all_and_the_build() {
    let d = tempfile::tempdir().unwrap();
    let exe = std::env::consts::EXE_SUFFIX;
    std::fs::write(d.path().join(format!("leep{exe}")), b"").unwrap();
    std::fs::write(d.path().join(format!("leep-server{exe}")), b"").unwrap();
    let e = check_bin_dir(d.path()).unwrap_err();
    for name in ["leep-git", "leep-mcp", "leep-soak"] {
        assert!(e.contains(name), "{e}");
    }
    assert!(
        e.contains("cargo build -p leep-cli -p leep-server -p leep-git -p leep-mcp -p leep-soak"),
        "{e}"
    );
    assert!(e.contains("lacks leep-git, leep-mcp, leep-soak:"), "{e}");
    for (b, _) in BINARIES {
        std::fs::write(d.path().join(format!("{b}{exe}")), b"").unwrap();
    }
    check_bin_dir(d.path()).unwrap();
}

/// Every `bin("NAME")` in the e2e tests names a binary in `BINARIES`, so
/// the check at the start covers what any test will run.
#[test]
fn every_binary_the_tests_run_is_in_the_list() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut todo = vec![dir];
    let mut seen = 0;
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                todo.push(p);
                continue;
            }
            if p.extension().is_none_or(|x| x != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            for part in text.split("bin(\"").skip(1) {
                let name = part.split('"').next().unwrap();
                if name == "NAME" {
                    continue;
                }
                seen += 1;
                assert!(
                    BINARIES.iter().any(|(b, _)| *b == name),
                    "{} runs `{name}`, which is not in common::BINARIES",
                    p.display()
                );
            }
        }
    }
    assert!(seen > 10, "found only {seen} uses");
}

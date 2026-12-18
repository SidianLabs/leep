//! No help page of this crate's binaries, at any depth and with `-h` or
//! `--help`, prints an environment variable's value: each variable a page
//! names is set to a sentinel and every page read again
//! (`leep_core::help_env`).

use std::path::Path;

// The command lives in the binary's main.rs, out of an integration test's
// reach, so hidden subcommands and options are not read here; hidden ones
// print no help line, and `hide_env_values` covers them all the same.

#[test]
fn help_prints_no_environment_value() {
    let scan = leep_core::help_env::help_leaks(Path::new(env!("CARGO_BIN_EXE_leep-server")), None);
    assert!(scan.usage >= 2, "{scan:?}");
    assert!(
        scan.pages.iter().any(|p| p == &["backup-verify"]),
        "{:?}",
        scan.pages
    );
    for v in ["LEEP_META", "LEEP_BLOBS", "LEEP_ADVERTISE_URL"] {
        assert!(
            scan.vars.iter().any(|n| n == v),
            "{v} not seen: {:?}",
            scan.vars
        );
    }
    assert!(scan.leaks.is_empty(), "{:?}", scan.leaks);
}

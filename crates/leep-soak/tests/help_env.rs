//! No help page of this crate's binaries, at any depth and with `-h` or
//! `--help`, prints an environment variable's value: each variable a page
//! names is set to a sentinel and every page read again
//! (`leep_core::help_env`).

use std::path::Path;

#[test]
fn help_prints_no_environment_value() {
    for bin in [
        env!("CARGO_BIN_EXE_leep-soak"),
        env!("CARGO_BIN_EXE_leep-swarm"),
        env!("CARGO_BIN_EXE_leep-land-bench"),
        env!("CARGO_BIN_EXE_leep-perf-compare"),
    ] {
        let scan = leep_core::help_env::help_leaks(Path::new(bin), None);
        assert!(scan.leaks.is_empty(), "{bin}: {:?}", scan.leaks);
    }
    let scan = leep_core::help_env::help_leaks(Path::new(env!("CARGO_BIN_EXE_leep-soak")), None);
    for v in ["LEEP_SOAK_POSTGRES_URL", "LEEP_TOKEN"] {
        assert!(
            scan.vars.iter().any(|n| n == v),
            "{v} not seen: {:?}",
            scan.vars
        );
    }
}

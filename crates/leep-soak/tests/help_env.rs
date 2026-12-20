//! No help page of this crate's binaries, at any depth and with `-h` or
//! `--help`, prints an environment variable's value: each variable a page
//! names is set to a sentinel and every page read again
//! (`leep_core::help_env`).

use std::path::Path;

#[test]
fn help_prints_no_environment_value() {
    for (bin, vars) in [
        (
            env!("CARGO_BIN_EXE_leep-soak"),
            &["LEEP_SOAK_POSTGRES_URL", "LEEP_TOKEN"][..],
        ),
        // These read no environment variable through an option today; the
        // scan still proves their help was read and prints none.
        (env!("CARGO_BIN_EXE_leep-swarm"), &[][..]),
        (env!("CARGO_BIN_EXE_leep-land-bench"), &[][..]),
        (env!("CARGO_BIN_EXE_leep-perf-compare"), &[][..]),
    ] {
        let scan = leep_core::help_env::help_leaks(Path::new(bin), None);
        assert!(scan.usage >= 2, "{bin}: no help page read: {scan:?}");
        for v in vars {
            assert!(
                scan.vars.iter().any(|n| n == v),
                "{bin}: {v} not seen: {:?}",
                scan.vars
            );
        }
        assert!(scan.leaks.is_empty(), "{bin}: {:?}", scan.leaks);
    }
}

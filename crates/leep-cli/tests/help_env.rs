//! No help page of `leep`, at any depth and with `-h` or `--help`, prints
//! an environment variable's value: each variable a page names is set to a
//! sentinel and every page read again (`leep_core::help_env`).

use std::path::Path;

/// Every subcommand a help page lists, at any depth.
fn visible(cmd: &clap::Command, path: &[String], out: &mut Vec<Vec<String>>) {
    for sc in cmd.get_subcommands() {
        if sc.is_hide_set() || sc.get_name() == "help" {
            continue;
        }
        let mut p = path.to_vec();
        p.push(sc.get_name().to_string());
        out.push(p.clone());
        visible(sc, &p, out);
    }
}

#[test]
fn help_prints_no_environment_value() {
    let bin = Path::new(env!("CARGO_BIN_EXE_leep"));
    let cmd = leep_cli::cli::command();
    // From the help text alone, the scan reaches every listed page.
    let scan = leep_core::help_env::help_leaks(bin, None);
    let mut want = Vec::new();
    visible(&cmd, &[], &mut want);
    assert!(want.iter().any(|p| p.len() == 2), "{want:?}");
    let missed: Vec<_> = want.iter().filter(|p| !scan.pages.contains(p)).collect();
    assert!(missed.is_empty(), "pages the scan missed: {missed:?}");
    assert!(
        scan.vars.iter().any(|n| n == "LEEP_AGENT_MODEL"),
        "{:?}",
        scan.vars
    );
    assert!(scan.leaks.is_empty(), "{:?}", scan.leaks);
    // And with the hidden subcommands and options of the command itself.
    let seen = scan.vars;
    let scan = leep_core::help_env::help_leaks(bin, Some(&cmd));
    assert!(
        seen.iter().all(|n| scan.vars.contains(n)),
        "{:?}",
        scan.vars
    );
    // `--server` no longer reads LEEP_SERVER through clap: the CLI reads
    // it apart, to compare it with the working copy's server (ADR 0136).
    assert!(
        !scan.vars.iter().any(|n| n == "LEEP_SERVER"),
        "{:?}",
        scan.vars
    );
    assert!(scan.leaks.is_empty(), "{:?}", scan.leaks);
}

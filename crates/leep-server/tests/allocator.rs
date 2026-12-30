//! The server binary's jemalloc settings (ADR 0159): the arena count
//! compiled into `main.rs` is the one jemalloc runs with, and an operator's
//! `_RJEM_MALLOC_CONF` wins over it. jemalloc prints its options at exit
//! when `stats_print` is set.
#![cfg(target_os = "linux")]

use std::process::Command;

fn narenas(conf: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_leep-server"))
        .arg("--version")
        .env("_RJEM_MALLOC_CONF", conf)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    text.lines()
        .find_map(|l| l.trim().strip_prefix("opt.narenas: "))
        .unwrap_or_else(|| panic!("no opt.narenas in: {text}"))
        .to_string()
}

#[test]
fn jemalloc_runs_with_four_arenas() {
    assert_eq!(narenas("stats_print:true"), "4");
}

#[test]
fn the_environment_wins_over_the_compiled_in_setting() {
    assert_eq!(narenas("stats_print:true,narenas:8"), "8");
}

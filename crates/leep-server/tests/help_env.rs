//! `--help` never prints a credential from the caller's environment: every
//! help page, subcommands included, read with each secret variable it names
//! set to a sentinel (`leep_core::help_env`).

#[test]
fn help_prints_no_credential_from_the_environment() {
    let scan =
        leep_core::help_env::help_leaks(std::path::Path::new(env!("CARGO_BIN_EXE_leep-server")));
    assert!(
        scan.leaks.is_empty(),
        "help pages printing a credential: {:?}",
        scan.leaks
    );
    assert!(
        scan.pages.len() >= 5,
        "{} help pages read",
        scan.pages.len()
    );
    let want: &[&str] = &[
        "LEEP_META",
        "LEEP_BLOBS",
        "LEEP_ADVERTISE_URL",
        "LEEP_PEER_URL_PREFIX",
    ];
    for w in want {
        assert!(
            scan.secrets.iter().any(|s| s == w),
            "{w} not found among {:?}",
            scan.secrets
        );
    }
}

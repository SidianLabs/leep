//! Labels a release build made in a Leep checkout with the checkout's base
//! changeset, so `leep --version` tells two local builds apart. An explicit
//! `LEEP_BUILD_SOURCE` (release archives, the server image) wins, and a build
//! without a checkout (a source archive, a git clone) stays unlabelled.

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=LEEP_BUILD_SOURCE");
    let var = |k| std::env::var(k).unwrap_or_default();
    // Not in debug builds: every commit moves the base, and each would then
    // rebuild this crate and all its tests.
    if !var("LEEP_BUILD_SOURCE").trim().is_empty() || var("PROFILE") != "release" {
        return;
    }
    let state = Path::new(&var("CARGO_MANIFEST_DIR")).join("../../.leep/state.json");
    // Cargo reruns a script forever over a path that does not exist.
    let Ok(text) = std::fs::read_to_string(&state) else {
        return;
    };
    println!("cargo:rerun-if-changed={}", state.display());
    if let Some(id) = base(&text) {
        println!("cargo:rustc-env=LEEP_BUILD_CHECKOUT={id}");
    }
}

/// The base in a working copy's `state.json`, as short as the CLI prints ids.
/// `None` for anything unexpected: a label must never fail a build.
pub fn base(state: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(state).ok()?;
    let id = v.get("base")?.as_str()?;
    (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id[..12].to_string())
}

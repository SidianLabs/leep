//! Tells `main.rs` whether this is a build in a Leep checkout, whose base
//! then labels `leep-server --version` as it labels `leep --version`, so an
//! operator can see which build a server runs. An explicit
//! `LEEP_BUILD_SOURCE` (release archives, the server image) wins, and a
//! build without a checkout (a source archive, a git clone) stays
//! unlabelled.
//!
//! The base itself is not passed on here: every commit moves it, and a
//! build script that reruns rebuilds the library and all its tests too.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=LEEP_BUILD_SOURCE");
    println!("cargo:rustc-check-cfg=cfg(leep_checkout)");
    let var = |k| std::env::var(k).unwrap_or_default();
    let state = std::path::Path::new(&var("CARGO_MANIFEST_DIR")).join("../../.leep/state.json");
    if var("LEEP_BUILD_SOURCE").trim().is_empty() && state.is_file() {
        println!("cargo:rustc-cfg=leep_checkout");
    }
}

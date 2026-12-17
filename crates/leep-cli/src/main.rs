/// The base of the checkout this is built in. Read here and not in the
/// library, so a commit, which moves it, relinks only this binary.
#[cfg(leep_checkout)]
const CHECKOUT: Option<[u8; 12]> = leep_core::build::checkout_base(include_bytes!(
    // Not found? The checkout is gone: `touch crates/leep-cli/build.rs`.
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../.leep/state.json")
));
#[cfg(not(leep_checkout))]
const CHECKOUT: Option<[u8; 12]> = None;

fn main() -> std::process::ExitCode {
    let checkout = CHECKOUT.as_ref().and_then(|c| std::str::from_utf8(c).ok());
    leep_cli::cli::main(checkout)
}

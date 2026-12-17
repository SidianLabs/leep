//! The build script's reading of the checkout it runs in.

#[allow(dead_code)]
#[path = "../build.rs"]
mod build;

#[test]
fn the_checkout_label_is_the_short_base_or_nothing() {
    let id = "0123456789ab".to_string() + &"c".repeat(52);
    let state = |base: serde_json::Value| serde_json::json!({ "base": base, "files": {} });
    assert_eq!(
        build::base(&state(id.clone().into()).to_string()).as_deref(),
        Some("0123456789ab")
    );
    for bad in [
        state(serde_json::Value::Null).to_string(),
        state("abc".into()).to_string(),
        state("é".repeat(32).into()).to_string(),
        "{}".into(),
        "not json".into(),
    ] {
        assert_eq!(build::base(&bad), None, "{bad}");
    }
}

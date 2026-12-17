//! Build identity for `--version` and `leep_build_info`.
//!
//! The workspace version alone can't tell two builds apart (a hot-patched
//! binary still says `0.0.1`), so whoever builds may label the build with
//! two environment variables read at compile time:
//!
//! - `LEEP_BUILD_SOURCE`: what was built, such as a Leep changeset id or a
//!   git commit;
//! - `LEEP_BUILD_DATE`: when, such as `2026-12-12` or an RFC 3339 time.
//!
//! Both are optional and taken verbatim: the build never runs git or touches
//! the network. Without them the version is the bare workspace version, or
//! for a `leep` built in a Leep checkout the checkout's base,
//! `0.0.1 (checkout f47f7c6806b9)`, which `leep-cli`'s `main.rs` reads with
//! [`checkout_base`]. That is a weaker claim than a source (the checkout
//! may have had uncommitted changes), so it has its own name and `leep
//! upgrade`, which compares sources, does not take it for one.

/// The version string for the calling crate: `0.0.1`, or
/// `0.0.1 (source f47f7c6806b9, built 2026-12-12)` when the build was
/// labelled. A macro so the variables are read where it expands: setting
/// them then rebuilds only the binary crate, not everything on `leep-core`.
#[macro_export]
macro_rules! build_version {
    () => {{
        static VERSION: ::std::sync::OnceLock<::std::string::String> = ::std::sync::OnceLock::new();
        VERSION
            .get_or_init(|| {
                $crate::build::describe(
                    env!("CARGO_PKG_VERSION"),
                    option_env!("LEEP_BUILD_SOURCE"),
                    option_env!("LEEP_BUILD_DATE"),
                    None,
                )
            })
            .as_str()
    }};
}

/// The build's source label, or `"unknown"` when the build was not
/// labelled. For a metric label, which can't be absent.
#[macro_export]
macro_rules! build_source {
    () => {
        $crate::build::label(option_env!("LEEP_BUILD_SOURCE")).unwrap_or("unknown")
    };
}

/// Format a version from its parts; empty labels count as absent, and a
/// source makes the checkout redundant.
pub fn describe(
    version: &str,
    source: Option<&str>,
    date: Option<&str>,
    checkout: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if let Some(s) = label(source) {
        parts.push(format!("source {s}"));
    } else if let Some(c) = label(checkout) {
        parts.push(format!("checkout {c}"));
    }
    if let Some(d) = label(date) {
        parts.push(format!("built {d}"));
    }
    if parts.is_empty() {
        version.to_string()
    } else {
        format!("{version} ({})", parts.join(", "))
    }
}

/// The first 12 digits of the base in a working copy's `state.json`, which
/// is its first field. `None` for anything unexpected: a label must never
/// fail a build. `const`, so the file itself does not end up in the binary.
pub const fn checkout_base(state: &[u8]) -> Option<[u8; 12]> {
    const START: &[u8] = b"{\"base\":\"";
    let end = START.len() + 64;
    if state.len() <= end || state[end] != b'"' {
        return None;
    }
    let mut i = 0;
    while i < START.len() {
        if state[i] != START[i] {
            return None;
        }
        i += 1;
    }
    let mut id = [0; 12];
    while i < end {
        if !state[i].is_ascii_hexdigit() {
            return None;
        }
        if i < START.len() + id.len() {
            id[i - START.len()] = state[i];
        }
        i += 1;
    }
    Some(id)
}

/// A usable label: trimmed, non-empty, one line of printable text. Anything
/// else is ignored rather than printed, so a stray newline in a build script
/// can't break `--version` output or a metric line.
pub fn label(value: Option<&str>) -> Option<&str> {
    let v = value?.trim();
    (!v.is_empty() && !v.chars().any(char::is_control)).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlabelled_build_is_the_bare_version() {
        assert_eq!(describe("0.0.1", None, None, None), "0.0.1");
        assert_eq!(describe("0.0.1", Some(""), Some("  "), Some("")), "0.0.1");
    }

    #[test]
    fn labels_are_shown_in_order() {
        assert_eq!(
            describe("0.0.1", Some("f47f7c6806b9"), Some("2026-12-12"), None),
            "0.0.1 (source f47f7c6806b9, built 2026-12-12)"
        );
        assert_eq!(
            describe("0.0.1", Some(" abc "), None, None),
            "0.0.1 (source abc)"
        );
        assert_eq!(
            describe("0.0.1", None, Some("2026-12-12"), None),
            "0.0.1 (built 2026-12-12)"
        );
    }

    #[test]
    fn a_checkout_shows_only_without_a_source() {
        assert_eq!(
            describe("0.0.1", Some(" "), None, Some("f47f7c6806b9")),
            "0.0.1 (checkout f47f7c6806b9)"
        );
        assert_eq!(
            describe("0.0.1", Some("abc"), None, Some("f47f7c6806b9")),
            "0.0.1 (source abc)"
        );
    }

    #[test]
    fn control_characters_drop_the_label() {
        assert_eq!(
            describe("0.0.1", Some("abc\ndef"), Some("x\u{1b}[31m"), None),
            "0.0.1"
        );
        assert_eq!(label(Some("abc\tdef")), None);
    }

    #[test]
    fn the_checkout_label_is_the_short_base_or_nothing() {
        let id = "0123456789ab".to_string() + &"c".repeat(52);
        let good = format!(r#"{{"base":"{id}","files":{{}}}}"#);
        assert_eq!(checkout_base(good.as_bytes()), Some(*b"0123456789ab"));
        for bad in [
            String::new(),
            r#"{"base":null,"files":{}}"#.into(),
            format!(r#"{{"base":"{}","files":{{}}}}"#, "é".repeat(32)),
            format!(r#"{{"base":"{id}0","files":{{}}}}"#),
            format!(r#"{{"files":{{}},"base":"{id}"}}"#),
            good[..40].into(),
        ] {
            assert_eq!(checkout_base(bad.as_bytes()), None, "{bad}");
        }
    }

    #[test]
    fn macros_expand_in_the_calling_crate() {
        // This crate is built without the variables in tests unless the
        // environment sets them; either way the output must agree.
        let v = crate::build_version!();
        assert!(v.starts_with(env!("CARGO_PKG_VERSION")), "{v}");
        assert_eq!(
            v,
            describe(
                env!("CARGO_PKG_VERSION"),
                option_env!("LEEP_BUILD_SOURCE"),
                option_env!("LEEP_BUILD_DATE"),
                None
            )
        );
        let s = crate::build_source!();
        assert!(!s.is_empty());
    }
}

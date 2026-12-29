//! Version handshake between a server and its clients (ADR 0120).
//!
//! Every server answer carries two headers: [`VERSION_HEADER`], the
//! server's workspace version (`0.0.1`), and [`FEATURES_HEADER`], the
//! comma-separated names in [`FEATURES`] as the server was built. A client
//! built from the same source knows the same names, so it can tell when the
//! server is newer than itself: a higher version, or a feature name it has
//! never heard of. It then says so, briefly and at most once a day, and how
//! to upgrade; nothing ever fails over it.
//!
//! A feature is named here once and for good: add a name when a change
//! gives the server a behaviour an older client cannot use, and never
//! rename or reuse one.

use std::cmp::Ordering;

use crate::api;

/// The server's workspace version, on every answer.
pub const VERSION_HEADER: &str = "leep-version";

/// The server's [`FEATURES`], comma-separated, on every answer.
pub const FEATURES_HEADER: &str = "leep-features";

/// In [`FEATURES`]: answers carry [`VERSION_HEADER`] and
/// [`FEATURES_HEADER`] (ADR 0120).
pub const FEATURE_VERSION_HEADERS: &str = "version-headers";

/// Every optional behaviour this build's server has, in the order
/// `GET /v1/ready` lists them. The client side reads the same list as
/// "what I know about".
pub const FEATURES: &[&str] = &[
    api::FEATURE_LAND_ID,
    api::FEATURE_INDEXING_RETRY,
    api::FEATURE_CHANGESET_RESCUE,
    api::FEATURE_LAND_CLEAN_BLOBS,
    api::FEATURE_BLOB_BATCH,
    api::FEATURE_BLOB_UPLOAD_BATCH,
    api::FEATURE_LANDED_COPIES,
    api::FEATURE_REVIEW_OVERLAPS,
    api::FEATURE_LAND_CHECK,
    api::FEATURE_REVIEW_REQUESTS_ME,
    FEATURE_VERSION_HEADERS,
    api::FEATURE_LINE_LOG,
    api::FEATURE_REVIEW_REFS,
    api::FEATURE_CONFLICT_RENAMES,
    api::FEATURE_BLOB_BATCH_ZSTD,
    api::FEATURE_LAND_CHECK_CONFLICTS_FIRST,
    api::FEATURE_SUBMIT,
    api::FEATURE_REVIEW_LAND_KEEPS_SESSION,
];

/// [`FEATURES`] as one header value.
pub fn features_header() -> String {
    FEATURES.join(",")
}

/// A `MAJOR.MINOR.PATCH` version. Anything after the patch number (`-rc.1`,
/// `+build`, ` (source …)`) is ignored: the handshake compares releases,
/// and two builds of one release are the same release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u64, pub u64, pub u64);

impl Version {
    /// Parse the leading `MAJOR.MINOR.PATCH` of `s`, with an optional `v`.
    pub fn parse(s: &str) -> Option<Version> {
        let s = s.trim();
        let s = s.strip_prefix('v').unwrap_or(s);
        let end = s
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(s.len());
        let mut parts = s[..end].split('.');
        let mut next = || parts.next().and_then(|p| p.parse::<u64>().ok());
        let v = Version(next()?, next()?, next()?);
        parts.next().is_none().then_some(v)
    }

    /// This build's version.
    pub fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).expect("workspace version is MAJOR.MINOR.PATCH")
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// What a server said about itself in its headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerInfo {
    /// `None` when the header was missing or not a version.
    pub version: Option<Version>,
    pub features: Vec<String>,
}

impl ServerInfo {
    /// From the two header values; `None` when neither was sent (a server
    /// older than the handshake, or something in between that dropped them).
    pub fn from_headers(version: Option<&str>, features: Option<&str>) -> Option<ServerInfo> {
        if version.is_none() && features.is_none() {
            return None;
        }
        let features = features
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|f| !f.is_empty() && f.len() <= 64 && !f.chars().any(char::is_control))
            .map(str::to_string)
            .collect();
        Some(ServerInfo {
            version: version.and_then(Version::parse),
            features,
        })
    }
}

/// How a client is behind its server: never constructed when it is not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skew {
    pub client: Version,
    /// Set when the server's version is higher than the client's.
    pub server: Option<Version>,
    /// Features the server has that the client does not know, sorted.
    pub missing: Vec<String>,
}

impl Skew {
    /// Compare a client of `client` version that knows `known` features
    /// with what a server said. `None` when the client is as new as the
    /// server or newer, or the server said nothing usable.
    pub fn between(client: Version, known: &[&str], server: &ServerInfo) -> Option<Skew> {
        let newer = server
            .version
            .filter(|v| v.cmp(&client) == Ordering::Greater);
        let mut missing: Vec<String> = server
            .features
            .iter()
            .filter(|f| !known.contains(&f.as_str()))
            .cloned()
            .collect();
        missing.sort();
        missing.dedup();
        // A server can't list a huge set of names in one warning line.
        missing.truncate(8);
        (newer.is_some() || !missing.is_empty()).then_some(Skew {
            client,
            server: newer,
            missing,
        })
    }

    /// A stable key for "this same skew": a client warns again on the same
    /// day only when it changes.
    pub fn key(&self) -> String {
        format!(
            "{}|{}|{}",
            self.client,
            self.server.map(|v| v.to_string()).unwrap_or_default(),
            self.missing.join(",")
        )
    }

    /// One or two short lines for a person or an agent, naming `program`
    /// (`leep`, `leep-mcp`) and how to upgrade.
    pub fn message(&self, program: &str) -> String {
        let what = match (&self.server, self.missing.is_empty()) {
            (Some(s), true) => format!("the server runs {s}"),
            (Some(s), false) => format!(
                "the server runs {s} and has features this build lacks: {}",
                self.missing.join(", ")
            ),
            (None, _) => format!(
                "the server has features this build lacks: {}",
                self.missing.join(", ")
            ),
        };
        format!(
            "note: {program} {} is older than its server ({what}).\n      \
             Upgrade with `leep upgrade` (updates leep and leep-mcp); \
             set LEEP_NO_VERSION_CHECK=1 to silence this.",
            self.client
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_and_order() {
        assert_eq!(Version::parse("0.0.1"), Some(Version(0, 0, 1)));
        assert_eq!(Version::parse("v1.2.3"), Some(Version(1, 2, 3)));
        assert_eq!(
            Version::parse("0.1.0 (source abc, built 2026-12-12)"),
            Some(Version(0, 1, 0))
        );
        assert_eq!(Version::parse("1.2.3-rc.1"), Some(Version(1, 2, 3)));
        assert_eq!(Version::parse("1.2"), None);
        assert_eq!(Version::parse("1.2.3.4"), None);
        assert_eq!(Version::parse("x"), None);
        assert!(Version(0, 10, 0) > Version(0, 9, 9));
        assert!(Version(1, 0, 0) > Version(0, 99, 99));
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn same_build_has_no_skew() {
        let me = Version::current();
        let info =
            ServerInfo::from_headers(Some(env!("CARGO_PKG_VERSION")), Some(&features_header()))
                .unwrap();
        assert_eq!(Skew::between(me, FEATURES, &info), None);
    }

    #[test]
    fn older_server_has_no_skew() {
        let info = ServerInfo::from_headers(Some("0.0.1"), Some("land-id")).unwrap();
        assert_eq!(Skew::between(Version(0, 2, 0), FEATURES, &info), None);
        assert_eq!(ServerInfo::from_headers(None, None), None);
    }

    #[test]
    fn newer_version_or_unknown_feature_is_skew() {
        let info = ServerInfo::from_headers(Some("0.2.0"), Some("land-id")).unwrap();
        let s = Skew::between(Version(0, 1, 0), FEATURES, &info).unwrap();
        assert_eq!(s.server, Some(Version(0, 2, 0)));
        assert!(s.missing.is_empty());
        assert!(s
            .message("leep")
            .contains("leep 0.1.0 is older than its server"));
        assert!(s.message("leep").contains("leep upgrade"));

        let info =
            ServerInfo::from_headers(Some("0.1.0"), Some("land-id, zeta,alpha,,alpha")).unwrap();
        let s = Skew::between(Version(0, 1, 0), FEATURES, &info).unwrap();
        assert_eq!(s.server, None);
        assert_eq!(s.missing, ["alpha", "zeta"]);
        assert!(s.message("leep-mcp").contains("lacks: alpha, zeta"));
        assert_ne!(
            s.key(),
            Skew {
                missing: vec![],
                ..s.clone()
            }
            .key()
        );
    }

    #[test]
    fn features_cover_ready_names() {
        assert!(FEATURES.contains(&api::FEATURE_BLOB_BATCH));
        assert!(features_header().split(',').all(|f| !f.is_empty()));
    }
}

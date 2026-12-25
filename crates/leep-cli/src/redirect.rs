//! Which redirects a request with credentials follows. `LEEP_EXTRA_HEADERS`
//! may hold a gateway's secret, and the HTTP library drops only the headers
//! it knows (`Authorization`) when a redirect leaves the host.

use reqwest::redirect::Policy;
use reqwest::Url;

use crate::error::CliError;

/// More hops than any working set-up has.
pub const MAX_HOPS: usize = 10;

/// Whether `to` is the address `from` is: the same scheme, host and port, or
/// its upgrade from http to https on the same port, where the default ports
/// count as the same.
pub fn same_address(from: &Url, to: &Url) -> bool {
    let scheme =
        from.scheme() == to.scheme() || (from.scheme() == "http" && to.scheme() == "https");
    // `port()` is none for a scheme's default port.
    scheme && from.host() == to.host() && from.port() == to.port()
}

/// Whether a request that went through `visited` may go on to `to`. Judged
/// from the last address: those before it were the same one, and one that
/// went to https does not come back.
fn follows(visited: &[Url], to: &Url) -> bool {
    visited.last().is_some_and(|from| same_address(from, to))
}

/// The route of a land that names the head it expects (ADR 0141).
const LAND_EXPECT_PATH: &str = "/v1/land/expect";

/// Whether a redirect keeps a land with an expected head on its route. A
/// 307 or 308 sends the body again, and `POST /v1/land` on an older
/// server would land it without comparing the head.
fn keeps_route(visited: &[Url], to: &Url) -> bool {
    // Each hop is held to this, so the first request's path is enough.
    !visited
        .first()
        .is_some_and(|f| f.path().ends_with(LAND_EXPECT_PATH))
        || to.path().ends_with(LAND_EXPECT_PATH)
}

/// Follow redirects at the same address and fail at any other, without
/// sending anything there. A land with an expected head is followed only
/// to its own route.
pub fn same_address_only() -> Policy {
    Policy::custom(|a| {
        if a.previous().len() > MAX_HOPS {
            return a.error("too many redirects");
        }
        if !keeps_route(a.previous(), a.url()) {
            let to = OtherRoute(shown(a.url()));
            return a.error(to);
        }
        if follows(a.previous(), a.url()) {
            return a.follow();
        }
        let to = Elsewhere(shown(a.url()));
        a.error(to)
    })
}

/// `url` without its query, which at a login page may hold a one-time code,
/// its fragment or its userinfo. The path stays: a server address names its
/// repository there, and the refusal must say where the redirect pointed.
pub(crate) fn shown(url: &Url) -> String {
    let mut u = url.clone();
    u.set_query(None);
    u.set_fragment(None);
    let _ = u.set_username("");
    let _ = u.set_password(None);
    u.to_string()
}

/// A redirect to another address, which it names.
#[derive(Debug)]
struct Elsewhere(String);

impl std::fmt::Display for Elsewhere {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "redirected to another address, {}", self.0)
    }
}

impl std::error::Error for Elsewhere {}

/// A redirect of a land with an expected head off its route, which it names.
#[derive(Debug)]
struct OtherRoute(String);

impl std::fmt::Display for OtherRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "redirected a land with an expected head to {}", self.0)
    }
}

impl std::error::Error for OtherRoute {}

const TO_ELSEWHERE: &str = "answered with a redirect to another address";
const OFF_ROUTE: &str = "redirected a land with an expected head";

/// Whether `e` is [`refusal`]'s: the client refused a redirect, so the
/// server that answered with it carried nothing out.
pub fn is_refusal(e: &CliError) -> bool {
    let m = e.message();
    m.contains(TO_ELSEWHERE) || m.contains(OFF_ROUTE)
}

/// The user error for a request to `from` that failed because it was
/// redirected to another address, or a land with an expected head off its
/// route.
pub fn refusal(from: &str, e: &reqwest::Error) -> Option<CliError> {
    let mut cur = std::error::Error::source(e);
    while let Some(err) = cur {
        if let Some(Elsewhere(to)) = err.downcast_ref() {
            return Some(CliError::user(format!(
                "{from} {TO_ELSEWHERE}, {to}; nothing was sent there"
            )));
        }
        if let Some(OtherRoute(to)) = err.downcast_ref() {
            return Some(
                CliError::user(format!(
                    "{from} {OFF_ROUTE} to {to}, which may not compare it; nothing was sent \
                     there, and nothing landed"
                ))
                .with_hint(
                    "something in front of the server rewrites the path of `POST \
                     /v1/land/expect`; it must pass that path on unchanged",
                ),
            );
        }
        cur = err.source();
    }
    None
}

/// The host (and port) a refused redirect went to, without anything else
/// the answer chose: for `leep config server`'s probe.
pub fn elsewhere_host(e: &reqwest::Error) -> Option<String> {
    let mut cur = std::error::Error::source(e);
    while let Some(err) = cur {
        if let Some(Elsewhere(to)) = err.downcast_ref() {
            let host = reqwest::Url::parse(to).ok().and_then(|u| {
                u.host_str().map(|h| {
                    format!(
                        "{h}{}",
                        u.port().map(|p| format!(":{p}")).unwrap_or_default()
                    )
                })
            });
            return Some(leep_core::redact::url(
                &host.unwrap_or_else(|| "another address".into()),
            ));
        }
        cur = err.source();
    }
    None
}

/// What to do about it when the Leep server was asked.
pub const ELSEWHERE_HINT: &str =
    "usually a gateway in front of the server asking for a login, because its service token \
     is missing or has expired: check LEEP_EXTRA_HEADERS. If the server has moved, point \
     this working copy at its new address with `leep config server URL` (or pass --server)";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_upgrade_to_https_is_the_same_address() {
        for (from, to, same) in [
            ("http://h/a", "http://h/b", true),
            ("http://h", "https://h", true),
            ("http://h:80", "https://h:443", true),
            ("http://h:7070", "https://h:7070", true),
            ("http://H", "https://h", true),
            ("http://h:7070", "https://h", false),
            ("http://h", "https://h:8443", false),
            ("https://h", "http://h", false),
            ("https://h:7070", "http://h:7070", false),
            ("https://h", "https://h:8443", false),
            ("https://h", "https://login.h", false),
            ("http://127.0.0.1:1", "http://localhost:1", false),
        ] {
            let url = |s: &str| Url::parse(s).unwrap();
            assert_eq!(same_address(&url(from), &url(to)), same, "{from} {to}");
        }
    }

    #[test]
    fn each_hop_is_judged_from_the_one_before() {
        let url = |s: &str| Url::parse(s).unwrap();
        let visited = [url("http://h/a"), url("https://h/a")];
        assert!(follows(&visited, &url("https://h/b")));
        assert!(!follows(&visited, &url("https://login.h/b")));
        assert!(!follows(&visited, &url("http://h/a")));
        assert!(!follows(&[], &url("https://h/b")));
    }

    #[test]
    fn a_land_with_an_expected_head_stays_on_its_route() {
        let url = |s: &str| Url::parse(s).unwrap();
        let expect = [url("http://h/v1/land/expect")];
        assert!(keeps_route(&expect, &url("https://h/v1/land/expect")));
        assert!(keeps_route(&expect, &url("http://h/repo/v1/land/expect")));
        assert!(!keeps_route(&expect, &url("http://h/v1/land")));
        assert!(!keeps_route(&expect, &url("http://h/v1/land/expect/")));
        assert!(!keeps_route(
            &expect,
            &url("http://h/v1/land?x=/v1/land/expect")
        ));
        let deeper = [
            url("http://h/v1/land/expect"),
            url("https://h/v1/land/expect"),
        ];
        assert!(!keeps_route(&deeper, &url("https://h/v1/land")));
        // Every other request follows as before.
        assert!(keeps_route(
            &[url("http://h/v1/land")],
            &url("https://h/v1/land")
        ));
        assert!(keeps_route(
            &[url("http://h/v1/refs")],
            &url("http://h/login")
        ));
    }

    #[test]
    fn a_login_address_is_shown_without_its_query() {
        let url = Url::parse("https://u:p@login.h/cdn/login?code=c#f").unwrap();
        assert_eq!(shown(&url), "https://login.h/cdn/login");
    }
}

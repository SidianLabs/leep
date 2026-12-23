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

/// Follow redirects at the same address and fail at any other, without
/// sending anything there.
pub fn same_address_only() -> Policy {
    Policy::custom(|a| {
        if a.previous().len() > MAX_HOPS {
            return a.error("too many redirects");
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

/// The user error for a request to `from` that failed because it was
/// redirected to another address.
pub fn refusal(from: &str, e: &reqwest::Error) -> Option<CliError> {
    let mut cur = std::error::Error::source(e);
    while let Some(err) = cur {
        if let Some(Elsewhere(to)) = err.downcast_ref() {
            return Some(CliError::user(format!(
                "{from} answered with a redirect to another address, {to}; nothing was sent there"
            )));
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
    fn a_login_address_is_shown_without_its_query() {
        let url = Url::parse("https://u:p@login.h/cdn/login?code=c#f").unwrap();
        assert_eq!(shown(&url), "https://login.h/cdn/login");
    }
}

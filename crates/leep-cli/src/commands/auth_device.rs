//! Browser login (ADR 0117): GitHub's device flow, then a Leep token.
//!
//! The CLI asks GitHub for a one-time code, the person approves it at
//! github.com/login/device (their GitHub session, 2FA and all), and the CLI
//! hands the resulting GitHub token to the Leep server once. The server
//! checks the person's organization membership and returns a signed Leep
//! token that every server of the operator accepts. The GitHub token is
//! never stored.

use std::time::{Duration, Instant};

use leep_core::api::{AgentTokenRequest, AuthConfigResponse, GithubLoginRequest, IssuedToken};
use serde::Deserialize;

use crate::error::{CliError, Result};
use crate::redirect::{self, same_address_only};

/// GitHub's web origin; `LEEP_GITHUB_URL` overrides it for tests.
pub fn github_url() -> String {
    std::env::var("LEEP_GITHUB_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "https://github.com".into())
        .trim_end_matches('/')
        .to_string()
}

fn http_with(redirects: reqwest::redirect::Policy) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(concat!("leep/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .redirect(redirects)
        .build()
        .map_err(|e| CliError::user(format!("cannot start an HTTP client: {e}")))
}

/// Without the address `e` names: a redirect's may hold a one-time code.
fn unreachable(server: &str, e: reqwest::Error) -> CliError {
    match redirect::refusal(&leep_core::redact::url(server), &e) {
        Some(refused) => refused.with_hint(redirect::ELSEWHERE_HINT),
        None => CliError::user(format!(
            "cannot reach {}: {}",
            leep_core::redact::url(server),
            e.without_url()
        )),
    }
}

fn github_unreachable(e: reqwest::Error) -> CliError {
    redirect::refusal("GitHub", &e)
        .unwrap_or_else(|| CliError::user(format!("cannot reach GitHub: {}", e.without_url())))
}

fn server_url(server: &str, path: &str) -> String {
    format!("{}{path}", server.trim_end_matches('/'))
}

/// The server's error text, from its `{"error": …}` body when it sent one.
fn server_error(resp: reqwest::blocking::Response) -> CliError {
    let status = resp.status();
    let body = resp.text().unwrap_or_default();
    let msg = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or_else(|| format!("server returned {status}"));
    CliError::user(msg)
}

/// `GET /v1/auth/config`; `None` when the server predates browser login.
pub fn auth_config(server: &str) -> Result<Option<AuthConfigResponse>> {
    let resp = http_with(same_address_only())?
        .get(server_url(server, "/v1/auth/config"))
        .send()
        .map_err(|e| unreachable(server, e))?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    Ok(resp.json().ok())
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(default = "five")]
    interval: u64,
    #[serde(default = "fifteen_minutes")]
    expires_in: u64,
}

fn five() -> u64 {
    5
}

fn fifteen_minutes() -> u64 {
    900
}

#[derive(Deserialize)]
struct TokenPoll {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    interval: Option<u64>,
}

/// Open `url` in the default browser; quietly does nothing if it cannot.
pub fn open_browser(url: &str) {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    } else if cfg!(windows) {
        let mut c = std::process::Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    let _ = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Run GitHub's device flow and return the GitHub access token. `say`
/// receives the lines to show the person.
pub fn github_device_flow(
    github: &str,
    client_id: &str,
    browser: bool,
    say: &mut dyn FnMut(&str),
) -> Result<String> {
    // The poll's body holds the device code, which a 307 would send on.
    let c = http_with(same_address_only())?;
    let resp = c
        .post(format!("{github}/login/device/code"))
        .header("accept", "application/json")
        .form(&[("client_id", client_id), ("scope", "read:org")])
        .send()
        .map_err(github_unreachable)?;
    if !resp.status().is_success() {
        return Err(CliError::user(format!(
            "GitHub refused to start a login ({}); is the OAuth app's device flow enabled?",
            resp.status()
        )));
    }
    let dc: DeviceCode = resp
        .json()
        .map_err(|e| CliError::user(format!("unexpected answer from GitHub: {e}")))?;
    say(&format!("First copy your one-time code: {}", dc.user_code));
    if browser {
        say(&format!(
            "Opening {} in your browser to approve it…",
            dc.verification_uri
        ));
        open_browser(&dc.verification_uri);
    } else {
        say(&format!("Then open {} and enter it.", dc.verification_uri));
    }
    let deadline = Instant::now() + Duration::from_secs(dc.expires_in);
    let mut interval = dc.interval.max(1);
    loop {
        std::thread::sleep(Duration::from_secs(interval));
        if Instant::now() >= deadline {
            return Err(CliError::user(
                "the code expired before it was approved; run `leep auth login` again",
            ));
        }
        let poll: TokenPoll = c
            .post(format!("{github}/login/oauth/access_token"))
            .header("accept", "application/json")
            .form(&[
                ("client_id", client_id),
                ("device_code", dc.device_code.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
            .send()
            .and_then(|r| r.json())
            .map_err(github_unreachable)?;
        if let Some(t) = poll.access_token.filter(|t| !t.is_empty()) {
            return Ok(t);
        }
        match poll.error.as_deref() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval = poll.interval.unwrap_or(interval + 5),
            Some("expired_token") => {
                return Err(CliError::user(
                    "the code expired; run `leep auth login` again",
                ))
            }
            Some("access_denied") => {
                return Err(CliError::user("the login was cancelled in the browser"))
            }
            Some(e) => return Err(CliError::user(format!("GitHub login failed: {e}"))),
            None => return Err(CliError::user("unexpected answer from GitHub")),
        }
    }
}

/// `POST /v1/auth/github`: trade the GitHub token for a Leep token. The
/// token is in the body, which a followed redirect would send on to wherever
/// it points, over http too, so none is followed.
pub fn exchange(server: &str, access_token: &str) -> Result<IssuedToken> {
    // Its own HTTP client, not `Client`: checked here instead.
    let url = reqwest::Url::parse(&server_url(server, "/v1/auth/github")).map_err(|e| {
        CliError::user(format!(
            "bad server URL {}: {e}",
            leep_core::redact::url(server)
        ))
    })?;
    crate::private::check_request(&reqwest::Method::POST, &url, "/v1/auth/github")?;
    let resp = http_with(reqwest::redirect::Policy::none())?
        .post(server_url(server, "/v1/auth/github"))
        .json(&GithubLoginRequest {
            access_token: access_token.to_string(),
        })
        .send()
        .map_err(|e| unreachable(server, e))?;
    if resp.status().is_redirection() {
        let to = resp.headers().get(reqwest::header::LOCATION);
        let to = to.and_then(|v| resp.url().join(v.to_str().ok()?).ok());
        let to = to.map_or_else(|| "another address".into(), |u| redirect::shown(&u));
        return Err(CliError::user(format!(
            "{} redirects logins to {to}, and the login was not sent there; if you \
             trust that address, log in with it as --server",
            leep_core::redact::url(server)
        ))
        .with_hint(redirect::ELSEWHERE_HINT));
    }
    if !resp.status().is_success() {
        return Err(server_error(resp));
    }
    resp.json().map_err(|e| {
        CliError::user(format!(
            "unexpected answer from {}: {e}",
            leep_core::redact::url(server)
        ))
    })
}

/// `POST /v1/auth/agent` with the caller's token.
pub fn delegate(server: &str, token: &str, req: &AgentTokenRequest) -> Result<IssuedToken> {
    let url = reqwest::Url::parse(&server_url(server, "/v1/auth/agent")).map_err(|e| {
        CliError::user(format!(
            "bad server URL {}: {e}",
            leep_core::redact::url(server)
        ))
    })?;
    crate::private::check_request(&reqwest::Method::POST, &url, "/v1/auth/agent")?;
    let resp = http_with(same_address_only())?
        .post(server_url(server, "/v1/auth/agent"))
        .bearer_auth(token)
        .json(req)
        .send()
        .map_err(|e| unreachable(server, e))?;
    if !resp.status().is_success() {
        return Err(server_error(resp));
    }
    resp.json().map_err(|e| {
        CliError::user(format!(
            "unexpected answer from {}: {e}",
            leep_core::redact::url(server)
        ))
    })
}

/// `30m`, `12h`, `7d` or plain seconds.
pub fn parse_ttl(s: &str) -> std::result::Result<u64, String> {
    let s = s.trim();
    let (num, mult) = match s.chars().last() {
        Some('s') => (&s[..s.len() - 1], 1),
        Some('m') => (&s[..s.len() - 1], 60),
        Some('h') => (&s[..s.len() - 1], 3600),
        Some('d') => (&s[..s.len() - 1], 86400),
        _ => (s, 1),
    };
    let n: u64 = num
        .parse()
        .map_err(|_| format!("{s:?}: expected a duration like 30m, 12h or 7d"))?;
    if n == 0 {
        return Err("a duration must be more than zero".into());
    }
    n.checked_mul(mult)
        .ok_or_else(|| "duration too long".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that answers each request with the next of `answers` and
    /// says what it was sent.
    fn stub(answers: Vec<String>) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for answer in answers {
                let (mut c, _) = listener.accept().unwrap();
                c.set_read_timeout(Some(Duration::from_millis(300)))
                    .unwrap();
                let (mut got, mut buf) = (Vec::new(), [0; 4096]);
                while let Ok(n @ 1..) = c.read(&mut buf) {
                    got.extend_from_slice(&buf[..n]);
                }
                c.write_all(answer.as_bytes()).unwrap();
                let _ = tx.send(String::from_utf8_lossy(&got).into_owned());
            }
        });
        (url, rx)
    }

    fn ok(body: &str) -> String {
        let n = body.len();
        format!("HTTP/1.1 200 OK\r\ncontent-length: {n}\r\nconnection: close\r\n\r\n{body}")
    }

    fn moved(to: &str) -> String {
        format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {to}\r\ncontent-length: 0\r\n\
             connection: close\r\n\r\n"
        )
    }

    /// Nothing arrived at the other address, and `e` names it without the
    /// query, which may hold a one-time code.
    fn assert_refused(e: &CliError, other: &str, reached: &std::sync::mpsc::Receiver<String>) {
        let sent = reached.recv_timeout(Duration::from_millis(500));
        assert!(sent.is_err(), "the other address got: {sent:?}");
        let text = format!("{e} {}", e.hint().unwrap_or_default());
        assert!(text.contains(&format!("{other}/login")), "{text}");
        assert!(!text.contains("one-time"), "{text}");
    }

    /// The server's address was chosen, and warned about if need be; where
    /// it points next was not.
    #[test]
    fn the_exchange_does_not_follow_a_redirect() {
        let (other, reached) = stub(vec![ok("{}")]);
        let (server, asked) = stub(vec![moved(&format!("{other}/login?code=one-time"))]);
        let e = exchange(&server, "gho_secret").unwrap_err();
        assert!(asked.recv().unwrap().contains("gho_secret"));
        assert_refused(&e, &other, &reached);
    }

    #[test]
    fn the_login_requests_stay_at_the_servers_address() {
        let (other, reached) = stub(vec![ok("{}")]);
        let away = moved(&format!("{other}/login?code=one-time"));
        // The second answer checks every hop, not only the first.
        let (server, _asked) = stub(vec![moved("/v1/auth/config"), away.clone()]);
        assert_refused(&auth_config(&server).unwrap_err(), &other, &reached);

        let (server, asked) = stub(vec![away]);
        let req = AgentTokenRequest {
            name: "w1".into(),
            ..Default::default()
        };
        let e = delegate(&server, "made-up-token", &req).unwrap_err();
        assert!(asked.recv().unwrap().contains("made-up-token"));
        assert_refused(&e, &other, &reached);
    }

    /// The poll holds the device code, which is good for a login.
    #[test]
    fn the_device_flow_stays_at_githubs_address() {
        let (other, reached) = stub(vec![ok("{}")]);
        let away = moved(&format!("{other}/login?code=one-time"));
        let (github, _asked) = stub(vec![away.clone()]);
        let flow = |github: &str| github_device_flow(github, "id", false, &mut |_| {}).unwrap_err();
        assert_refused(&flow(&github), &other, &reached);

        let code =
            r#"{"device_code":"dc-secret","user_code":"U","verification_uri":"v","interval":1}"#;
        let (github, asked) = stub(vec![ok(code), away]);
        assert_refused(&flow(&github), &other, &reached);
        let _start = asked.recv().unwrap();
        assert!(asked.recv().unwrap().contains("dc-secret"));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_ttl("90").unwrap(), 90);
        assert_eq!(parse_ttl("30m").unwrap(), 1800);
        assert_eq!(parse_ttl("12h").unwrap(), 43200);
        assert_eq!(parse_ttl("7d").unwrap(), 604800);
        assert!(parse_ttl("0h").is_err());
        assert!(parse_ttl("soon").is_err());
    }
}

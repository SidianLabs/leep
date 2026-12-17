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

/// GitHub's web origin; `LEEP_GITHUB_URL` overrides it for tests.
pub fn github_url() -> String {
    std::env::var("LEEP_GITHUB_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "https://github.com".into())
        .trim_end_matches('/')
        .to_string()
}

fn http() -> Result<reqwest::blocking::Client> {
    http_with(reqwest::redirect::Policy::default())
}

fn http_with(redirects: reqwest::redirect::Policy) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(concat!("leep/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .redirect(redirects)
        .build()
        .map_err(|e| CliError::user(format!("cannot start an HTTP client: {e}")))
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
    let resp = http()?
        .get(server_url(server, "/v1/auth/config"))
        .send()
        .map_err(|e| CliError::user(format!("cannot reach {server}: {e}")))?;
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
    let c = http()?;
    let resp = c
        .post(format!("{github}/login/device/code"))
        .header("accept", "application/json")
        .form(&[("client_id", client_id), ("scope", "read:org")])
        .send()
        .map_err(|e| CliError::user(format!("cannot reach GitHub: {e}")))?;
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
            .map_err(|e| CliError::user(format!("cannot reach GitHub: {e}")))?;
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
    let resp = http_with(reqwest::redirect::Policy::none())?
        .post(server_url(server, "/v1/auth/github"))
        .json(&GithubLoginRequest {
            access_token: access_token.to_string(),
        })
        .send()
        .map_err(|e| CliError::user(format!("cannot reach {server}: {e}")))?;
    if resp.status().is_redirection() {
        let to = resp.headers().get(reqwest::header::LOCATION);
        let to = to.and_then(|v| v.to_str().ok()).unwrap_or("elsewhere");
        return Err(CliError::user(format!(
            "{server} redirects logins to {to}, and the login was not sent there; if you \
             trust that address, log in with it as --server"
        )));
    }
    if !resp.status().is_success() {
        return Err(server_error(resp));
    }
    resp.json()
        .map_err(|e| CliError::user(format!("unexpected answer from {server}: {e}")))
}

/// `POST /v1/auth/agent` with the caller's token.
pub fn delegate(server: &str, token: &str, req: &AgentTokenRequest) -> Result<IssuedToken> {
    let resp = http()?
        .post(server_url(server, "/v1/auth/agent"))
        .bearer_auth(token)
        .json(req)
        .send()
        .map_err(|e| CliError::user(format!("cannot reach {server}: {e}")))?;
    if !resp.status().is_success() {
        return Err(server_error(resp));
    }
    resp.json()
        .map_err(|e| CliError::user(format!("unexpected answer from {server}: {e}")))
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

    /// A server that answers one request with `answer` and then says what
    /// it was sent.
    fn one_answer(answer: String) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            c.set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let (mut got, mut buf) = (Vec::new(), [0; 4096]);
            while let Ok(n @ 1..) = c.read(&mut buf) {
                got.extend_from_slice(&buf[..n]);
            }
            c.write_all(answer.as_bytes()).unwrap();
            let _ = tx.send(String::from_utf8_lossy(&got).into_owned());
        });
        (url, rx)
    }

    /// The server's address was chosen, and warned about if need be; where
    /// it points next was not.
    #[test]
    fn the_exchange_does_not_follow_a_redirect() {
        let (other, reached) =
            one_answer("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}".to_string());
        let (server, asked) = one_answer(format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {other}/v1/auth/github\r\n\
             content-length: 0\r\n\r\n"
        ));
        let e = exchange(&server, "gho_secret").unwrap_err().to_string();
        assert!(asked.recv().unwrap().contains("gho_secret"));
        let sent = reached.recv_timeout(Duration::from_secs(1));
        assert!(sent.is_err(), "the other address got: {sent:?}");
        assert!(e.contains(&format!("{other}/v1/auth/github")), "{e}");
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

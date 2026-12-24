//! `leep upgrade`: replace `leep` and `leep-mcp` with the latest prebuilt
//! release, checked against its manifest's SHA-256 (ADR 0120).

use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use leep_core::outln;
use leep_core::version::Version;
use reqwest::blocking::Response;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, LOCATION};
use serde::Serialize;

use crate::client::parse_extra_headers;
use crate::error::{CliError, ErrorKind, Result};
use crate::redirect;
use crate::release::{self, Manifest};

#[derive(Args, Debug)]
pub struct UpgradeArgs {
    /// Only say whether a newer release exists; change nothing.
    #[arg(long)]
    pub check: bool,
    /// Install this release (`0.2.0`) instead of the latest; going back to
    /// an older one needs --force too.
    #[arg(long, value_name = "VERSION")]
    pub to: Option<String>,
    /// Release base URL (default: $LEEP_RELEASES_URL, else the Leep release
    /// site). Its `manifest.json` names the archives.
    #[arg(long, value_name = "URL")]
    pub from: Option<String>,
    /// Install even when this build is the same release or newer.
    #[arg(long)]
    pub force: bool,
    /// Install into DIR instead of the directory holding this `leep`.
    #[arg(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,
}

/// What `leep upgrade --json` prints.
#[derive(Serialize)]
struct Report {
    current: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_source: Option<String>,
    latest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_source: Option<String>,
    target: Option<String>,
    update_available: bool,
    installed: Vec<String>,
}

/// Whether the release is worth installing over this build: a higher
/// version, or the same version built from another known source (a release
/// rebuilt from a newer changeset keeps its version until one is tagged).
pub fn is_newer(
    current: Version,
    current_source: Option<&str>,
    latest: Version,
    latest_source: Option<&str>,
) -> bool {
    match latest.cmp(&current) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => {
            matches!((current_source, latest_source), (Some(a), Some(b)) if a != b)
        }
    }
}

/// `server`/`token` are this command's Leep server and token: sent with
/// release downloads only when they go to that same server's origin over
/// HTTPS (or to localhost), as a gateway that serves both may ask for it.
pub fn run(
    args: &UpgradeArgs,
    server: Option<&str>,
    token: Option<&str>,
    extra: Option<&str>,
    json: bool,
) -> Result<i32> {
    let base = args
        .from
        .clone()
        .or_else(|| std::env::var(release::BASE_ENV).ok())
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| release::DEFAULT_BASE.to_string());
    let fetch = Fetcher::new(server, token, extra)?;
    let manifest_url = release::manifest_url(&base, args.to.as_deref());
    let manifest = Manifest::parse(&fetch.get(&manifest_url, None)?).map_err(|e| {
        CliError::new(
            ErrorKind::Server,
            format!("{}: {e}", leep_core::redact::url(&manifest_url)),
        )
    })?;

    let current = Version::current();
    let current_source = leep_core::build::label(option_env!("LEEP_BUILD_SOURCE"));
    let latest = manifest.version();
    let latest_source = manifest
        .source
        .as_deref()
        .and_then(|s| leep_core::build::label(Some(s)));
    let targets = release::targets();
    let picked = manifest.pick(&targets);
    let newer = is_newer(current, current_source, latest, latest_source);
    let mut report = Report {
        current: current.to_string(),
        current_source: current_source.map(str::to_string),
        latest: latest.to_string(),
        latest_source: latest_source.map(str::to_string),
        target: picked.map(|(t, _)| t.to_string()),
        update_available: newer && picked.is_some(),
        installed: Vec::new(),
    };
    let now = describe(current, current_source);
    let then = describe(latest, latest_source);

    let Some((target, artifact)) = picked else {
        let msg = no_build(&then, manifest.targets.keys());
        if args.check {
            return finish(json, &report, &format!("leep {now} is installed; {msg}."));
        }
        return Err(CliError::user(msg).with_hint(
            "build from source instead: cargo install --locked --git <leep repository> leep-cli leep-mcp",
        ));
    };

    if args.check {
        let line = if newer {
            format!(
                "leep {now} is installed; {then} is available for {target}: run `leep upgrade`."
            )
        } else {
            format!("leep {now} is up to date (latest release: {then}).")
        };
        return finish(json, &report, &line);
    }
    if !newer && !args.force {
        let line = if latest < current {
            format!("leep {now} is newer than the release {then}; nothing to do (--force installs it anyway).")
        } else {
            format!("leep {now} is up to date; nothing to do (--force reinstalls).")
        };
        return finish(json, &report, &line);
    }

    let dir = match &args.dir {
        Some(d) => d.clone(),
        None => install_dir()?,
    };
    let url = release::resolve_url(&manifest_url, &artifact.url).map_err(CliError::user)?;
    if !json {
        eprintln!("{}", downloading(target, &then, &url));
    }
    let bytes = fetch.get(&url, artifact.size)?;
    // The file name only: a signed address keeps its signature in the query.
    let path = url.split(['?', '#']).next().unwrap_or(&url);
    let name = path.rsplit('/').next().unwrap_or(path);
    release::verify(&bytes, &artifact.sha256, name)
        .map_err(|e| CliError::new(ErrorKind::Server, e))?;
    let files = release::extract(&bytes).map_err(|e| {
        CliError::new(
            ErrorKind::Server,
            format!("{}: {e}", crate::fmt::one_line(name)),
        )
    })?;
    let done = release::install(&dir, &files, &runs).map_err(CliError::user)?;
    report.installed = done.iter().map(|p| p.display().to_string()).collect();
    report.update_available = false;
    let mut line = format!("upgraded leep {now} -> {then}:");
    for p in &done {
        line.push_str(&format!("\n  {}", p.display()));
    }
    if cfg!(windows) {
        line.push_str("\nThe old files are kept as *.old until the next upgrade.");
    }
    finish(json, &report, &line)
}

/// A version and the source it was built from, which a manifest names.
fn describe(v: Version, source: Option<&str>) -> String {
    match source {
        Some(s) => format!("{v} (source {})", crate::fmt::one_line(s)),
        None => v.to_string(),
    }
}

/// The manifest's targets are its own words: shown, not obeyed.
fn no_build<'a>(then: &str, targets: impl Iterator<Item = &'a String>) -> String {
    let have: Vec<String> = targets.map(|t| crate::fmt::one_line(t)).collect();
    format!(
        "release {then} has no build for this machine ({} {}; it has {})",
        std::env::consts::OS,
        std::env::consts::ARCH,
        have.join(", ")
    )
}

fn downloading(target: &str, then: &str, url: &str) -> String {
    format!(
        "downloading {} release {then} from {}",
        crate::fmt::one_line(target),
        crate::fmt::one_line(&leep_core::redact::url(url))
    )
}

/// Whether the program at `path` runs here: `--version` exits 0. Catches a
/// build for a newer C library or another CPU before it replaces anything.
fn runs(path: &std::path::Path) -> std::result::Result<(), String> {
    let out = std::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        // What the downloaded binary wrote is shown, not obeyed by the terminal.
        Err(crate::fmt::server_text(
            String::from_utf8_lossy(&out.stderr).trim(),
        ))
    }
}

fn finish(json: bool, report: &Report, line: &str) -> Result<i32> {
    if json {
        crate::commands::print_json(report)?;
    } else {
        outln!("{line}");
    }
    Ok(0)
}

/// The directory holding the running `leep`, with symlinks resolved, so a
/// link in `~/bin` upgrades the file it points to.
fn install_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| CliError::user(format!("cannot tell where this leep is installed: {e}")))?;
    exe.parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| CliError::user("cannot tell where this leep is installed; use --dir"))
}

/// Downloads, with the server's credentials only for the server's origin.
struct Fetcher {
    http: reqwest::blocking::Client,
    origin: Option<(String, String, Option<u16>)>,
    auth: HeaderMap,
}

fn origin_of(url: &reqwest::Url) -> (String, String, Option<u16>) {
    (
        url.scheme().to_string(),
        url.host_str().unwrap_or("").to_ascii_lowercase(),
        url.port_or_known_default(),
    )
}

/// `e`'s text without the address a redirect led to, whose query may hold a
/// signature.
fn without_url(e: std::io::Error) -> String {
    let text = e.to_string();
    match e.into_inner().map(|e| e.downcast::<reqwest::Error>()) {
        Some(Ok(e)) => e.without_url().to_string(),
        _ => text,
    }
}

fn http() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(600))
        .user_agent(concat!("leep/", env!("CARGO_PKG_VERSION"), " upgrade"))
        // Followed by hand: the credentials must stay behind.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| CliError::user(format!("cannot start an HTTP client: {e}")))
}

impl Fetcher {
    /// `token` and `extra` (the text of
    /// [`EXTRA_HEADERS_ENV`](crate::client::EXTRA_HEADERS_ENV)) are what the
    /// CLI lets go to `server` ([`crate::credentials`]).
    fn new(server: Option<&str>, token: Option<&str>, extra: Option<&str>) -> Result<Fetcher> {
        let http = http()?;
        let origin = server
            .and_then(|s| reqwest::Url::parse(s).ok())
            .filter(|u| {
                u.scheme() == "https" || matches!(u.host_str(), Some("localhost" | "127.0.0.1"))
            })
            .map(|u| origin_of(&u));
        let mut auth = HeaderMap::new();
        if origin.is_some() {
            if let Some(extra) = extra {
                auth = parse_extra_headers(extra)?;
            }
            if let Some(t) = token.map(str::trim).filter(|t| !t.is_empty()) {
                if let Ok(mut v) = HeaderValue::from_str(&format!("Bearer {t}")) {
                    v.set_sensitive(true);
                    auth.insert(AUTHORIZATION, v);
                }
            }
        }
        Ok(Fetcher { http, origin, auth })
    }

    /// GET `url` and what it redirects to: release sites keep their files on
    /// another host. The credentials go to the server's origin only, and not
    /// once a redirect has left it.
    fn follow(&self, mut url: reqwest::Url) -> std::result::Result<Response, String> {
        let mut trusted = true;
        for _ in 0..=redirect::MAX_HOPS {
            trusted = trusted && self.origin.as_ref() == Some(&origin_of(&url));
            let mut req = self.http.get(url.clone());
            if self.origin.as_ref() == Some(&origin_of(&url)) {
                crate::credentials::before_request();
            }
            if trusted {
                req = req.headers(self.auth.clone());
            }
            // Named without its query, where release sites put signatures.
            let resp = req
                .send()
                .map_err(|e| format!("{} at {}", e.without_url(), redirect::shown(&url)))?;
            let to = match resp.status().as_u16() {
                301 | 302 | 303 | 307 | 308 => resp.headers().get(LOCATION),
                _ => None,
            };
            let Some(to) = to else {
                return Ok(resp);
            };
            let to = to.to_str().map_err(|e| e.to_string())?;
            url = url.join(to).map_err(|e| format!("bad redirect: {e}"))?;
        }
        Err("too many redirects".into())
    }

    /// GET `url` whole; `size`, when known, caps and checks the length.
    fn get(&self, url: &str, size: Option<u64>) -> Result<Vec<u8>> {
        // The address comes from the manifest: shown, not obeyed.
        let shown = crate::fmt::one_line(&leep_core::redact::url(url));
        let parsed = reqwest::Url::parse(url)
            .map_err(|e| CliError::user(format!("bad release URL {shown}: {e}")))?;
        let resp = self.follow(parsed).map_err(|e| {
            CliError::new(
                ErrorKind::Unreachable,
                format!("cannot download {shown}: {e}"),
            )
            .with_hint(format!(
                "check the network, or point {} / --from at another release site",
                release::BASE_ENV
            ))
        })?;
        let status = resp.status();
        if !status.is_success() {
            let kind = match status.as_u16() {
                401 | 403 => ErrorKind::Auth,
                404 => ErrorKind::NotFound,
                _ => ErrorKind::Server,
            };
            let hint = match status.as_u16() {
                404 => "no release there: check --to / --from, or the release site",
                401 | 403 => {
                    "the release site wants credentials: set LEEP_TOKEN for its Leep server"
                }
                _ => "try again later",
            };
            return Err(CliError::new(kind, format!("{shown}: HTTP {status}")).with_hint(hint));
        }
        let cap = size
            .unwrap_or(release::MAX_ARCHIVE_BYTES)
            .min(release::MAX_ARCHIVE_BYTES);
        let mut body = Vec::new();
        use std::io::Read;
        resp.take(cap + 1).read_to_end(&mut body).map_err(|e| {
            CliError::new(
                ErrorKind::Unreachable,
                format!("download of {shown} broke off: {}", without_url(e)),
            )
        })?;
        if body.len() as u64 > cap || size.is_some_and(|s| s != body.len() as u64) {
            return Err(CliError::new(
                ErrorKind::Server,
                format!(
                    "{shown}: got {} bytes, the manifest says {}; nothing was installed",
                    body.len(),
                    size.map_or_else(|| format!("at most {cap}"), |s| s.to_string())
                ),
            ));
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the manifest names (its source, targets, the artifact's
    /// address, file name and checksum) and what a downloaded binary
    /// prints are shown plainly.
    #[test]
    fn a_manifests_text_is_shown_plainly() {
        use crate::fmt::hostile::{assert_plain, TEXT};
        let v = Version::current();
        let then = describe(v, Some(TEXT));
        let targets = [TEXT.to_string()];
        let url = format!("https://releases.test/{TEXT}?sig=x");
        let mut lines = vec![
            then.clone(),
            no_build(&then, targets.iter()),
            downloading(TEXT, &then, &url),
            release::verify(b"x", TEXT, TEXT).unwrap_err(),
        ];
        let bad = serde_json::json!({
            "schema": release::SCHEMA, "version": "0.2.0",
            "targets": {TEXT: {"url": "", "sha256": "0"}}
        });
        lines.push(release::Manifest::parse(bad.to_string().as_bytes()).unwrap_err());
        let (server, _a) = site(vec![
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
        ]);
        let f = Fetcher::new(None, None, None).unwrap();
        lines.push(
            f.get(&format!("{server}/{TEXT}"), None)
                .unwrap_err()
                .to_string(),
        );
        assert_plain(&lines, lines.len() - 1);
    }

    /// A downloaded binary that fails says why on stderr; its lines are
    /// shown escaped and indented.
    #[cfg(unix)]
    #[test]
    fn a_failing_binarys_output_is_shown_plainly() {
        use crate::fmt::hostile::assert_plain;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("leep");
        std::fs::write(&bin, "#!/bin/sh\nprintf 'one \\033[2J\\342\\200\\256 \\303\\251\\ntwo\\rthree\\n' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Another test thread forking while the file was open for writing
        // can make it busy for a moment.
        let mut said = runs(&bin).unwrap_err();
        for _ in 0..20 {
            if !said.contains("busy") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            said = runs(&bin).unwrap_err();
        }
        let lines: Vec<String> = said.split('\n').map(str::to_string).collect();
        assert_plain(&lines, 0);
        assert_eq!(lines, ["one \\u{1b}[2J\\u{202e} é", "  two\\rthree"]);
    }

    /// Answers each request with the next of `answers` and says what it was
    /// sent.
    fn site(answers: Vec<String>) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for answer in answers {
                let (mut c, _) = listener.accept().unwrap();
                let (mut got, mut buf) = (Vec::new(), [0; 4096]);
                while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = c.read(&mut buf).unwrap();
                    got.extend_from_slice(&buf[..n]);
                }
                let _ = tx.send(String::from_utf8_lossy(&got).to_lowercase());
                c.write_all(answer.as_bytes()).unwrap();
            }
        });
        (url, rx)
    }

    fn answer(status: &str, to: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nlocation: {to}\r\ncontent-length: 2\r\n\
             connection: close\r\n\r\nok"
        )
    }

    /// A failure past a redirect names the address without its query.
    #[test]
    fn a_failed_download_does_not_show_a_signed_address() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let cut = "HTTP/1.1 200 OK\r\ncontent-length: 9\r\nconnection: close\r\n\r\nok";
        let (short, _a) = site(vec![cut.to_string()]);
        for (to, says) in [(&dead, dead.as_str()), (&short, "broke off")] {
            let (server, _b) = site(vec![answer("302 Found", &format!("{to}/a?sig=one-time"))]);
            let f = Fetcher::new(None, None, None).unwrap();
            let e = f.get(&format!("{server}/x"), None).unwrap_err().to_string();
            assert!(e.contains(says) && !e.contains("one-time"), "{e}");
        }
    }

    /// Release sites redirect downloads to another host, which gets no
    /// credentials, nor does a site it sends the download back to.
    #[test]
    fn a_download_is_followed_without_the_credentials() {
        let (store, stored) = site(vec![answer("302 Found", "/b"), answer("200 OK", "/")]);
        let (server, asked) = site(vec![
            answer("302 Found", "/a"),
            answer("302 Found", &format!("{store}/a")),
        ]);
        let mut auth = HeaderMap::new();
        auth.insert("x-test-gate", HeaderValue::from_static("gate-secret"));
        auth.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer leep-secret"),
        );
        let f = Fetcher {
            http: http().unwrap(),
            origin: Some(origin_of(&reqwest::Url::parse(&server).unwrap())),
            auth,
        };
        assert_eq!(f.get(&format!("{server}/x"), None).unwrap(), b"ok");
        for _ in 0..2 {
            let r = asked.recv().unwrap();
            assert!(
                r.contains("gate-secret") && r.contains("leep-secret"),
                "{r}"
            );
        }
        for _ in 0..2 {
            let r = stored.recv().unwrap();
            assert!(!r.contains("secret"), "{r}");
        }
    }

    #[test]
    fn newer_means_a_higher_version_or_another_build_of_it() {
        let v = Version(0, 1, 0);
        assert!(is_newer(v, None, Version(0, 2, 0), None));
        assert!(!is_newer(v, None, Version(0, 0, 9), Some("x")));
        assert!(
            !is_newer(v, None, v, Some("abc")),
            "unlabelled build: can't tell"
        );
        assert!(!is_newer(v, Some("abc"), v, Some("abc")));
        assert!(is_newer(v, Some("abc"), v, Some("def")));
        assert!(!is_newer(v, Some("abc"), v, None));
    }
}

//! `leep upgrade`: replace `leep` and `leep-mcp` with the latest prebuilt
//! release, checked against its manifest's SHA-256 (ADR 0120).

use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use leep_core::outln;
use leep_core::version::Version;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
use serde::Serialize;

use crate::client::{parse_extra_headers, EXTRA_HEADERS_ENV};
use crate::error::{CliError, ErrorKind, Result};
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
    json: bool,
) -> Result<i32> {
    let base = args
        .from
        .clone()
        .or_else(|| std::env::var(release::BASE_ENV).ok())
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| release::DEFAULT_BASE.to_string());
    let fetch = Fetcher::new(server, token)?;
    let manifest_url = release::manifest_url(&base, args.to.as_deref());
    let manifest = Manifest::parse(&fetch.get(&manifest_url, None)?)
        .map_err(|e| CliError::new(ErrorKind::Server, format!("{manifest_url}: {e}")))?;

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
    let describe = |v: Version, s: Option<&str>| match s {
        Some(s) => format!("{v} (source {s})"),
        None => v.to_string(),
    };
    let now = describe(current, current_source);
    let then = describe(latest, latest_source);

    let Some((target, artifact)) = picked else {
        let have: Vec<&str> = manifest.targets.keys().map(String::as_str).collect();
        let msg = format!(
            "release {then} has no build for this machine ({} {}; it has {})",
            std::env::consts::OS,
            std::env::consts::ARCH,
            have.join(", ")
        );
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
        eprintln!("downloading {target} release {then} from {url}");
    }
    let bytes = fetch.get(&url, artifact.size)?;
    let name = url.rsplit('/').next().unwrap_or(&url);
    release::verify(&bytes, &artifact.sha256, name)
        .map_err(|e| CliError::new(ErrorKind::Server, e))?;
    let files = release::extract(&bytes)
        .map_err(|e| CliError::new(ErrorKind::Server, format!("{name}: {e}")))?;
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
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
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

impl Fetcher {
    fn new(server: Option<&str>, token: Option<&str>) -> Result<Fetcher> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(600))
            .user_agent(concat!("leep/", env!("CARGO_PKG_VERSION"), " upgrade"))
            .build()
            .map_err(|e| CliError::user(format!("cannot start an HTTP client: {e}")))?;
        let origin = server
            .and_then(|s| reqwest::Url::parse(s).ok())
            .filter(|u| {
                u.scheme() == "https" || matches!(u.host_str(), Some("localhost" | "127.0.0.1"))
            })
            .map(|u| origin_of(&u));
        let mut auth = HeaderMap::new();
        if origin.is_some() {
            if let Ok(extra) = std::env::var(EXTRA_HEADERS_ENV) {
                auth = parse_extra_headers(&extra)?;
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

    /// GET `url` whole; `size`, when known, caps and checks the length.
    fn get(&self, url: &str, size: Option<u64>) -> Result<Vec<u8>> {
        let parsed = reqwest::Url::parse(url)
            .map_err(|e| CliError::user(format!("bad release URL {url}: {e}")))?;
        let mut req = self.http.get(parsed.clone());
        if self.origin.as_ref() == Some(&origin_of(&parsed)) {
            req = req.headers(self.auth.clone());
        }
        let resp = req.send().map_err(|e| {
            CliError::new(
                ErrorKind::Unreachable,
                format!("cannot download {url}: {e}"),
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
            return Err(CliError::new(kind, format!("{url}: HTTP {status}")).with_hint(hint));
        }
        let cap = size
            .unwrap_or(release::MAX_ARCHIVE_BYTES)
            .min(release::MAX_ARCHIVE_BYTES);
        let mut body = Vec::new();
        use std::io::Read;
        resp.take(cap + 1).read_to_end(&mut body).map_err(|e| {
            CliError::new(
                ErrorKind::Unreachable,
                format!("download of {url} broke off: {e}"),
            )
        })?;
        if body.len() as u64 > cap || size.is_some_and(|s| s != body.len() as u64) {
            return Err(CliError::new(
                ErrorKind::Server,
                format!(
                    "{url}: got {} bytes, the manifest says {}; nothing was installed",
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

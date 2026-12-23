//! Prebuilt releases: the manifest, picking this machine's archive,
//! checking it, and putting its binaries in place (ADR 0120).
//!
//! A release directory holds `manifest.json` ([`Manifest`]) and one
//! `.tar.gz` archive per target, each holding `leep` and `leep-mcp`
//! (`.exe` on Windows). `scripts/release.sh` writes it; `install.sh`,
//! `install.ps1` and `leep upgrade` read it. Nothing is installed unless the
//! archive's SHA-256 is the one the manifest names.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use leep_core::version::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Where releases live unless `LEEP_RELEASES_URL` or `--from` says
/// otherwise: the latest manifest is `<base>/manifest.json`, a pinned one
/// `<base>/<version>/manifest.json`.
pub const DEFAULT_BASE: &str = "https://leep.sidian.dev/dl/v1/releases";

/// The environment variable naming another release base URL.
pub const BASE_ENV: &str = "LEEP_RELEASES_URL";

/// The manifest format this build reads.
pub const SCHEMA: u32 = 1;

/// The binaries every archive carries, without `.exe`.
pub const BINARIES: [&str; 2] = ["leep", "leep-mcp"];

/// Archives larger than this are refused before download completes.
pub const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

/// `manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    /// `MAJOR.MINOR.PATCH`.
    pub version: String,
    /// What was built (a Leep changeset id or a git commit), the
    /// `LEEP_BUILD_SOURCE` of the binaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// When, as `LEEP_BUILD_DATE`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// By Rust target triple, such as `x86_64-unknown-linux-gnu`.
    pub targets: BTreeMap<String, Artifact>,
}

/// One target's archive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    /// Absolute, or relative to the manifest's own URL.
    pub url: String,
    /// Lowercase hex SHA-256 of the archive.
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

impl Manifest {
    /// Parse and check a manifest: a known schema, a version, and for
    /// every target a URL and a 64-digit hex SHA-256.
    pub fn parse(bytes: &[u8]) -> Result<Manifest, String> {
        let m: Manifest =
            serde_json::from_slice(bytes).map_err(|e| format!("not a release manifest: {e}"))?;
        if m.schema != SCHEMA {
            return Err(format!(
                "release manifest schema {} is not one this build reads ({SCHEMA}); \
                 install the latest release with install.sh or install.ps1",
                m.schema
            ));
        }
        if Version::parse(&m.version).is_none() {
            return Err(format!(
                "release manifest version {:?} is not MAJOR.MINOR.PATCH",
                m.version
            ));
        }
        if m.targets.is_empty() {
            return Err("release manifest lists no targets".into());
        }
        for (t, a) in &m.targets {
            if a.url.trim().is_empty() {
                return Err(format!(
                    "release manifest: target {} has no url",
                    crate::fmt::one_line(t)
                ));
            }
            if a.sha256.len() != 64 || !a.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!(
                    "release manifest: target {} has no valid sha256 (64 hex digits)",
                    crate::fmt::one_line(t)
                ));
            }
        }
        Ok(m)
    }

    pub fn version(&self) -> Version {
        Version::parse(&self.version).expect("checked by parse")
    }

    /// The first of `targets` this release has.
    pub fn pick<'a>(&'a self, targets: &[&str]) -> Option<(&'a str, &'a Artifact)> {
        targets
            .iter()
            .find_map(|t| self.targets.get_key_value(*t))
            .map(|(k, v)| (k.as_str(), v))
    }
}

/// The manifest URL under `base`: the latest, or a pinned `version`.
pub fn manifest_url(base: &str, version: Option<&str>) -> String {
    let base = base.trim_end_matches('/');
    match version {
        Some(v) => format!("{base}/{}/manifest.json", v.trim_start_matches('v')),
        None => format!("{base}/manifest.json"),
    }
}

/// An artifact URL made absolute against its manifest's URL.
pub fn resolve_url(manifest_url: &str, url: &str) -> Result<String, String> {
    let base = reqwest::Url::parse(manifest_url).map_err(|e| {
        format!(
            "bad release URL {}: {e}",
            leep_core::redact::url(manifest_url)
        )
    })?;
    base.join(url)
        .map(|u| u.to_string())
        .map_err(|e| format!("bad archive URL {}: {e}", leep_core::redact::url(url)))
}

/// This machine's targets, most fitting first. The build's own target
/// (`LEEP_BUILD_TARGET` at compile time, set by `scripts/release.sh`) leads.
pub fn targets() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    if let Some(t) = leep_core::build::label(option_env!("LEEP_BUILD_TARGET")) {
        out.push(t);
    }
    let guess: &[&'static str] = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => &["x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"],
        ("linux", "aarch64") => &["aarch64-unknown-linux-gnu", "aarch64-unknown-linux-musl"],
        ("macos", "aarch64") => &["aarch64-apple-darwin"],
        ("macos", "x86_64") => &["x86_64-apple-darwin"],
        ("windows", "x86_64") => &["x86_64-pc-windows-msvc"],
        // Windows on Arm runs x64 binaries too.
        ("windows", "aarch64") => &["aarch64-pc-windows-msvc", "x86_64-pc-windows-msvc"],
        _ => &[],
    };
    for t in guess {
        if !out.contains(t) {
            out.push(t);
        }
    }
    out
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Refuse `bytes` unless their SHA-256 is `expected`.
pub fn verify(bytes: &[u8], expected: &str, what: &str) -> Result<(), String> {
    let got = sha256_hex(bytes);
    if got.eq_ignore_ascii_case(expected.trim()) {
        Ok(())
    } else {
        Err(format!(
            "checksum mismatch for {}: the manifest says sha256 {}, \
             the download is {got}; nothing was installed. Try again; if it repeats, \
             the release or something between you and it is broken",
            crate::fmt::one_line(what),
            crate::fmt::one_line(expected)
        ))
    }
}

/// The file name of `bin` on this platform.
pub fn exe_name(bin: &str) -> String {
    format!("{bin}{}", std::env::consts::EXE_SUFFIX)
}

/// The [`BINARIES`] in a `.tar.gz` archive, found by file name at any depth.
/// Anything else in it is skipped; a binary missing from it is an error.
pub fn extract(archive: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let wanted: Vec<String> = BINARIES.iter().map(|b| exe_name(b)).collect();
    let mut found: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let gz = flate2::read::GzDecoder::new(archive);
    let mut tar = tar::Archive::new(gz);
    let entries = tar
        .entries()
        .map_err(|e| format!("the archive is not a .tar.gz: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("the archive is damaged: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| format!("the archive is damaged: {e}"))?
            .into_owned();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !wanted.iter().any(|w| w == name) || found.contains_key(name) {
            continue;
        }
        let mut data = Vec::new();
        entry
            .by_ref()
            .take(MAX_ARCHIVE_BYTES)
            .read_to_end(&mut data)
            .map_err(|e| format!("the archive is damaged: {e}"))?;
        found.insert(name.to_string(), data);
    }
    for w in &wanted {
        if !found.contains_key(w) {
            return Err(format!("the archive has no {w}"));
        }
    }
    Ok(wanted
        .into_iter()
        .map(|w| {
            let data = found.remove(&w).expect("checked above");
            (w, data)
        })
        .collect())
}

/// Put `files` (name, bytes) into `dir`, replacing what is there, all or
/// nothing as far as the file system allows: every new file is written and
/// flushed beside its target first, then each is renamed into place. On
/// Unix a rename replaces a running binary atomically; Windows cannot
/// replace a running `.exe`, so the old one is renamed aside to
/// `<name>.old` first and removed on the next upgrade. If a rename fails,
/// the ones already done are put back. `check` sees each written file
/// before anything is renamed (`leep upgrade` runs it with `--version`), so
/// a build this machine cannot run replaces nothing.
pub fn install(
    dir: &Path,
    files: &[(String, Vec<u8>)],
    check: &dyn Fn(&Path) -> Result<(), String>,
) -> Result<Vec<PathBuf>, String> {
    let fail = |what: &str, p: &Path, e: std::io::Error| {
        let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
            "; run it as a user who may write there, or reinstall into a directory you own \
             with install.sh / install.ps1"
        } else {
            ""
        };
        format!("cannot {what} {}: {e}{hint}", p.display())
    };
    std::fs::create_dir_all(dir).map_err(|e| fail("create", dir, e))?;
    remove_leftovers(dir);
    let mut staged = Vec::new();
    for (name, data) in files {
        // `.new-leep.exe`: still an `.exe`, so Windows will run it for `check`.
        let tmp = dir.join(format!(".new-{name}"));
        let write = || -> std::io::Result<()> {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(data)?;
            f.sync_all()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
            }
            Ok(())
        };
        if let Err(e) = write() {
            let _ = std::fs::remove_file(&tmp);
            for (t, _, _) in &staged {
                let _ = std::fs::remove_file(t);
            }
            return Err(fail("write", &tmp, e));
        }
        staged.push((tmp, dir.join(name), dir.join(format!("{name}.old"))));
    }
    for (tmp, target, _) in &staged {
        if let Err(e) = check(tmp) {
            for (t, _, _) in &staged {
                let _ = std::fs::remove_file(t);
            }
            return Err(format!(
                "the new {} does not run on this machine, so nothing was installed: {e}",
                target.file_name().unwrap_or_default().to_string_lossy()
            ));
        }
    }
    let mut done: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    for (tmp, target, old) in &staged {
        let had_old = target.exists();
        let swap = || -> std::io::Result<()> {
            if had_old {
                if cfg!(windows) {
                    let _ = std::fs::remove_file(old);
                    std::fs::rename(target, old)?;
                } else {
                    // Kept only to put back if a later rename fails.
                    let _ = std::fs::remove_file(old);
                    std::fs::hard_link(target, old)
                        .or_else(|_| std::fs::copy(target, old).map(|_| ()))?;
                }
            }
            std::fs::rename(tmp, target)
        };
        if let Err(e) = swap() {
            if had_old && cfg!(windows) && !target.exists() {
                let _ = std::fs::rename(old, target);
            }
            for (target, old, had) in done.iter().rev() {
                if *had {
                    let _ = std::fs::rename(old, target);
                } else {
                    let _ = std::fs::remove_file(target);
                }
            }
            for (t, _, _) in &staged {
                let _ = std::fs::remove_file(t);
            }
            return Err(fail("replace", target, e));
        }
        done.push((target.clone(), old.clone(), had_old));
    }
    remove_leftovers(dir);
    Ok(done.into_iter().map(|(t, _, _)| t).collect())
}

/// `<name>.old` files of earlier upgrades. On Windows the one of the running
/// program stays until it exits; it goes next time.
fn remove_leftovers(dir: &Path) {
    for b in BINARIES {
        let _ = std::fs::remove_file(dir.join(format!("{}.old", exe_name(b))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (name, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            b.append_data(&mut h, name, *data).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn manifest_parses_and_picks_a_target() {
        let m = Manifest::parse(
            format!(
                r#"{{"schema":1,"version":"0.2.0","source":"abc","date":"2026-12-13",
                "targets":{{"x86_64-unknown-linux-gnu":{{"url":"0.2.0/a.tar.gz","sha256":"{SHA}","size":5}},
                "aarch64-apple-darwin":{{"url":"https://x.test/b.tar.gz","sha256":"{SHA}"}}}},
                "later":"ignored"}}"#
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(m.version(), Version(0, 2, 0));
        assert_eq!(m.source.as_deref(), Some("abc"));
        let (t, a) = m
            .pick(&["nope", "aarch64-apple-darwin", "x86_64-unknown-linux-gnu"])
            .unwrap();
        assert_eq!(t, "aarch64-apple-darwin");
        assert_eq!(a.size, None);
        assert!(m.pick(&["nope"]).is_none());
        let url = manifest_url("https://h.test/dl/v1/releases/", None);
        assert_eq!(url, "https://h.test/dl/v1/releases/manifest.json");
        assert_eq!(
            resolve_url(&url, "0.2.0/a.tar.gz").unwrap(),
            "https://h.test/dl/v1/releases/0.2.0/a.tar.gz"
        );
        assert_eq!(
            resolve_url(&url, "https://x.test/b.tar.gz").unwrap(),
            "https://x.test/b.tar.gz"
        );
        assert_eq!(
            manifest_url("https://h.test/r", Some("v0.2.0")),
            "https://h.test/r/0.2.0/manifest.json"
        );
    }

    #[test]
    fn bad_manifests_are_refused_with_reasons() {
        let cases = [
            ("{", "not a release manifest"),
            (r#"{"schema":2,"version":"0.1.0","targets":{}}"#, "schema 2"),
            (
                r#"{"schema":1,"version":"latest","targets":{}}"#,
                "MAJOR.MINOR.PATCH",
            ),
            (
                r#"{"schema":1,"version":"0.1.0","targets":{}}"#,
                "no targets",
            ),
            (
                r#"{"schema":1,"version":"0.1.0","targets":{"t":{"url":"a","sha256":"xyz"}}}"#,
                "valid sha256",
            ),
            (
                r#"{"schema":1,"version":"0.1.0","targets":{"t":{"url":" ","sha256":"00"}}}"#,
                "no url",
            ),
        ];
        for (text, want) in cases {
            let e = Manifest::parse(text.as_bytes()).unwrap_err();
            assert!(e.contains(want), "{text}: {e}");
        }
    }

    #[test]
    fn checksum_mismatch_is_refused() {
        let data = b"archive bytes";
        let good = sha256_hex(data);
        assert_eq!(good.len(), 64);
        verify(data, &good, "a.tar.gz").unwrap();
        verify(data, &good.to_uppercase(), "a.tar.gz").unwrap();
        let e = verify(b"archive bytez", &good, "a.tar.gz").unwrap_err();
        assert!(e.contains("checksum mismatch for a.tar.gz"), "{e}");
        assert!(e.contains("nothing was installed"), "{e}");
    }

    #[test]
    fn extract_finds_both_binaries_and_nothing_else() {
        let leep = exe_name("leep");
        let mcp = exe_name("leep-mcp");
        let a = tar_gz(&[
            (&format!("leep-0.2.0-t/{leep}"), b"L"),
            ("leep-0.2.0-t/README.md", b"readme"),
            (&format!("leep-0.2.0-t/{mcp}"), b"M"),
        ]);
        let got = extract(&a).unwrap();
        assert_eq!(
            got,
            vec![(leep.clone(), b"L".to_vec()), (mcp, b"M".to_vec())]
        );
        let e = extract(&tar_gz(&[(&leep, b"L")])).unwrap_err();
        assert!(e.contains("has no leep-mcp"), "{e}");
        assert!(extract(b"not gzip").is_err());
    }

    #[test]
    fn install_replaces_both_and_leaves_no_temporaries() {
        // The names an archive holds: `.exe` on Windows, where the old files
        // are renamed aside and cleaned up by those names.
        let (leep, mcp) = (exe_name("leep"), exe_name("leep-mcp"));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(&leep), b"old").unwrap();
        let files = vec![
            (leep.clone(), b"new leep".to_vec()),
            (mcp.clone(), b"new mcp".to_vec()),
        ];
        let refused = install(dir.path(), &files, &|_| Err("no".into())).unwrap_err();
        assert!(
            refused.contains("does not run on this machine"),
            "{refused}"
        );
        assert_eq!(std::fs::read(dir.path().join(&leep)).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let done = install(dir.path(), &files, &|_| Ok(())).unwrap();
        assert_eq!(done.len(), 2);
        assert_eq!(std::fs::read(dir.path().join(&leep)).unwrap(), b"new leep");
        assert_eq!(std::fs::read(dir.path().join(&mcp)).unwrap(), b"new mcp");
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let mut want = [leep, mcp.clone()];
        want.sort();
        assert_eq!(names, want);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(&mcp))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }

    #[test]
    fn this_machine_has_a_target() {
        let t = targets();
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert!(t.contains(&"x86_64-unknown-linux-gnu"));
        }
    }
}

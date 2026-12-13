//! Telling the user, at most once a day, that this build is older than its
//! server (ADR 0120).
//!
//! The client reads the server's version and features from the headers on
//! answers it gets anyway ([`observe`]), so the check costs no request. At
//! the end of a command (`leep`) or tool call (`leep-mcp`), [`notice`]
//! compares them with this build and, when the server is newer, returns a
//! short note naming `leep upgrade`, unless the same note was given in the
//! last day. Nothing here ever fails a command: a state file that cannot be
//! read or written only means the note may repeat.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use leep_core::version::{ServerInfo, Skew, Version, FEATURES, FEATURES_HEADER, VERSION_HEADER};
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};

/// Set to anything but empty or `0` to never show the note.
pub const DISABLE_ENV: &str = "LEEP_NO_VERSION_CHECK";

/// How long the same note stays quiet once shown.
pub const QUIET_SECS: u64 = 24 * 60 * 60;

/// The file holding when each program last showed which note.
pub const STATE_FILE: &str = "version-check.json";

/// The newest server headers seen by this process.
static SEEN: Mutex<Option<ServerInfo>> = Mutex::new(None);

/// Remember what the answer's headers say about its server.
pub fn observe(headers: &HeaderMap) {
    let get = |k: &str| headers.get(k).and_then(|v| v.to_str().ok());
    if let Some(info) = ServerInfo::from_headers(get(VERSION_HEADER), get(FEATURES_HEADER)) {
        *SEEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(info);
    }
}

/// What the last answer said, if any answer said anything.
pub fn seen() -> Option<ServerInfo> {
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Whether [`DISABLE_ENV`] turns the note off.
pub fn disabled() -> bool {
    std::env::var(DISABLE_ENV).is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0")
}

/// Where the state lives: `$XDG_STATE_HOME/leep`, else on Windows
/// `%LOCALAPPDATA%\leep`, else `~/.local/state/leep`.
pub fn state_dir() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    if let Some(x) = var("XDG_STATE_HOME") {
        return Some(PathBuf::from(x).join("leep"));
    }
    if cfg!(windows) {
        if let Some(l) = var("LOCALAPPDATA") {
            return Some(PathBuf::from(l).join("leep"));
        }
    }
    var("HOME").map(|h| PathBuf::from(h).join(".local").join("state").join("leep"))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The note for `program` (`leep`, `leep-mcp`) after this process's
/// requests, if one is due.
pub fn notice(program: &str) -> Option<String> {
    if disabled() {
        return None;
    }
    let skew = Skew::between(Version::current(), FEATURES, &seen()?)?;
    let path = state_dir().map(|d| d.join(STATE_FILE));
    due(path.as_deref(), program, &skew, now()).then(|| skew.message(program))
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    shown: BTreeMap<String, Shown>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Shown {
    /// Seconds since the epoch.
    at: u64,
    key: String,
}

/// Whether `program` should show `skew` at `now`, recording it in `path`
/// when so. Due when it never showed one, the skew changed, or a day has
/// passed. Without a usable state file it is always due.
pub fn due(path: Option<&Path>, program: &str, skew: &Skew, now: u64) -> bool {
    let Some(path) = path else { return true };
    let mut state: State = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let key = skew.key();
    if let Some(s) = state.shown.get(program) {
        if s.key == key && now.saturating_sub(s.at) < QUIET_SECS && s.at <= now {
            return false;
        }
    }
    state
        .shown
        .insert(program.to_string(), Shown { at: now, key });
    let _ = save(path, &state);
    true
}

/// Write by rename, so two processes never leave half a file.
fn save(path: &Path, state: &State) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(state)?)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    fn skew(server: &str) -> Skew {
        let info = ServerInfo::from_headers(Some(server), Some("land-id")).unwrap();
        Skew::between(Version(0, 0, 1), FEATURES, &info).unwrap()
    }

    #[test]
    fn shown_once_a_day_per_program() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join(STATE_FILE);
        let s = skew("0.1.0");
        let t = 1_800_000_000;
        assert!(due(Some(&path), "leep", &s, t), "first time");
        assert!(!due(Some(&path), "leep", &s, t + 1), "same day");
        assert!(!due(Some(&path), "leep", &s, t + QUIET_SECS - 1));
        assert!(due(Some(&path), "leep-mcp", &s, t + 2), "other program");
        assert!(due(Some(&path), "leep", &s, t + QUIET_SECS), "a day later");
        assert!(!due(Some(&path), "leep", &s, t + QUIET_SECS + 5));
        // A different skew (the server moved on again) is news.
        assert!(due(Some(&path), "leep", &skew("0.2.0"), t + QUIET_SECS + 6));
        // A clock that went backwards does not silence it for good.
        assert!(due(Some(&path), "leep", &skew("0.2.0"), t));
    }

    #[test]
    fn unreadable_state_still_warns_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILE);
        std::fs::write(&path, b"not json").unwrap();
        let s = skew("0.1.0");
        assert!(due(Some(&path), "leep", &s, 10));
        assert!(!due(Some(&path), "leep", &s, 11));
        assert!(due(None, "leep", &s, 12), "no state dir: always due");
    }

    #[test]
    fn observe_reads_the_headers() {
        let mut h = HeaderMap::new();
        observe(&h);
        h.insert(VERSION_HEADER, HeaderValue::from_static("9.9.9"));
        h.insert(
            FEATURES_HEADER,
            HeaderValue::from_static("land-id,new-thing"),
        );
        observe(&h);
        let info = seen().unwrap();
        assert_eq!(info.version, Some(Version(9, 9, 9)));
        assert_eq!(info.features, ["land-id", "new-thing"]);
    }
}

//! A warning when two agent sessions take turns in one working copy. The
//! working copy lock (`wc_lock`) keeps two commands apart, but not two
//! agents: each sees the other's edits as its own uncommitted work, and one
//! commits or lands the other's half-done files. Each command that writes
//! the working copy records its session in `.leep/last-session.json`; one
//! from a different session within [`RECENT`] prints a warning. It never
//! refuses, and says nothing when either command has no session key.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::state::{atomic_write_cache, DIR};

pub const FILE: &str = "last-session.json";
/// `0` turns the warning off.
pub const WARN_ENV: &str = "LEEP_SESSION_WARN";
/// How recent the other session's write must be to warn.
pub const RECENT: Duration = Duration::from_secs(15 * 60);

/// What is kept: a hash of the key, not the key, and the start of it to
/// show; the key itself is not a secret (every commit records it), but a
/// warning has no need to print it whole.
#[derive(Debug, Serialize, Deserialize)]
struct Last {
    key_sha256: String,
    shown: String,
    at: u64,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn hash(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// Characters of a key [`shown`] keeps: enough to tell sessions apart.
const SHOWN_CHARS: usize = 9;

/// The start of a key, enough to tell sessions apart in a message, made
/// safe to print. Also applied to what the file says, which another
/// agent's key or a hand edit wrote: the server takes only printable ASCII
/// keys (`leep_core::coord::check_key`), but nothing on this machine checks
/// `LEEP_AGENT_SESSION` or the file before they get here.
pub fn shown(key: &str) -> String {
    let mut chars = key.chars();
    let cut: String = chars.by_ref().take(SHOWN_CHARS).collect();
    let more = if chars.next().is_some() { "…" } else { "" };
    format!("{}{more}", crate::fmt::one_line(&cut))
}

/// What the file says to show, cut to what [`shown`] writes (its
/// characters and the `…`) and made safe to print.
fn from_file(stored: &str) -> String {
    let mut chars = stored.chars();
    let cut: String = chars.by_ref().take(SHOWN_CHARS + 1).collect();
    let more = if chars.next().is_some() { "…" } else { "" };
    format!("{}{more}", crate::fmt::one_line(&cut))
}

/// The warning for a command of session `key` writing in the working copy
/// at `root` at `at` (Unix seconds), if another session wrote there within
/// [`RECENT`]; and record `key` as the last. Best effort: a file that
/// cannot be read or written only loses the warning.
pub fn check(root: &Path, key: Option<&str>, at: u64) -> Option<String> {
    let key = key.map(str::trim).filter(|k| !k.is_empty())?;
    let path = root.join(DIR).join(FILE);
    let last: Option<Last> = crate::records::read_plain(&path, None)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let me = hash(key);
    let warning = last.filter(|l| l.key_sha256 != me).and_then(|l| {
        let ago = at.checked_sub(l.at)?;
        (ago <= RECENT.as_secs()).then(|| {
            let mins = ago / 60;
            let when = if mins == 0 {
                "less than a minute ago".to_string()
            } else {
                format!("{mins} min ago")
            };
            format!(
                "warning: another agent session ({}) wrote in this working copy {when}; \
                 two agents in one folder see each other's edits as their own. Give each \
                 its own folder: `leep workspace add`",
                from_file(&l.shown)
            )
        })
    });
    let rec = Last {
        key_sha256: me,
        shown: shown(key),
        at,
    };
    if let Ok(b) = serde_json::to_vec(&rec) {
        let _ = atomic_write_cache(&path, &b);
    }
    warning
}

/// [`check`] for the command now running; prints the warning on stderr
/// unless [`WARN_ENV`] is `0`. The session is recorded either way, so the
/// other agent still hears of this one.
pub fn note(root: &Path, key: Option<&str>) {
    let warning = check(root, key, now());
    if std::env::var(WARN_ENV).is_ok_and(|v| v.trim() == "0") {
        return;
    }
    if let Some(w) = warning {
        eprintln!("{w}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wc() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join(DIR)).unwrap();
        d
    }

    #[test]
    fn another_recent_session_warns_and_the_same_one_does_not() {
        let d = wc();
        let a = "leep-aaaaaaaaaaaaaaaa";
        let b = "leep-bbbbbbbbbbbbbbbb";
        assert_eq!(check(d.path(), Some(a), 1000), None, "first use");
        assert_eq!(check(d.path(), Some(a), 1100), None, "same session");
        let w = check(d.path(), Some(b), 1100 + 180).unwrap();
        assert!(w.contains("(leep-aaaa…)") && w.contains("3 min ago"), "{w}");
        assert!(!w.contains(a), "never the whole key: {w}");
        // b is now the last; a after b warns, naming b.
        let w = check(d.path(), Some(a), 1300).unwrap();
        assert!(w.contains("leep-bbbb…"), "{w}");
    }

    #[test]
    fn no_key_or_an_old_write_says_nothing() {
        let d = wc();
        check(d.path(), Some("leep-aaaaaaaaaaaaaaaa"), 1000);
        assert_eq!(check(d.path(), None, 1010), None);
        assert_eq!(check(d.path(), Some(" "), 1010), None);
        // A command without a key leaves the last one in place.
        let later = 1000 + RECENT.as_secs() + 1;
        assert_eq!(check(d.path(), Some("leep-bbbbbbbbbbbbbbbb"), later), None);
    }

    #[test]
    fn what_the_file_says_is_printed_short_and_escaped() {
        let d = wc();
        let evil = Last {
            key_sha256: "x".into(),
            shown: format!("\u{1b}[2J\u{202e}{}", "y".repeat(5000)),
            at: 1000,
        };
        std::fs::write(
            d.path().join(DIR).join(FILE),
            serde_json::to_vec(&evil).unwrap(),
        )
        .unwrap();
        let w = check(d.path(), Some("leep-aaaaaaaaaaaaaaaa"), 1010).unwrap();
        assert!(!w.contains('\u{1b}') && !w.contains('\u{202e}'), "{w:?}");
        assert!(w.contains("\\u{1b}"), "{w}");
        assert!(w.len() < 400, "{} bytes", w.len());
        // And a key from the environment, before it is written.
        check(d.path(), Some("leep-\nforged line"), 1020);
        let text = std::fs::read_to_string(d.path().join(DIR).join(FILE)).unwrap();
        let last: Last = serde_json::from_str(&text).unwrap();
        assert!(!last.shown.contains('\n'), "{last:?}");
    }

    #[test]
    fn the_file_holds_no_key() {
        let d = wc();
        check(d.path(), Some("leep-0123456789abcdef"), 1);
        let text = std::fs::read_to_string(d.path().join(DIR).join(FILE)).unwrap();
        assert!(!text.contains("0123456789abcdef"), "{text}");
    }
}

//! The working copy lock, `.leep/lock`: a command that writes the working
//! copy's files or `.leep` holds it exclusive from before it reads the
//! state to its exit, and `status` and `diff`, which read the files, hold it
//! shared. Without it two commands in one folder could each read the same
//! state and write their own result over the other's, leaving files of two
//! branches under the state of one (ADR 0132).
//!
//! It is an OS file lock (`flock` on Unix, `LockFileEx` on Windows), so a
//! process that is killed releases it; nothing is left to clean up. A
//! command waits up to [`LOCK_WAIT_ENV`] seconds (default
//! [`DEFAULT_WAIT`]) for it, then fails with the conflict exit code.
//!
//! **Order.** The working copy lock is always taken before the cache lock
//! ([`crate::cache`]): a command takes it before its first use of the
//! cache, and `leep cache prune`, which holds the cache lock exclusive,
//! never takes a working copy lock. So neither ever waits for the other
//! while holding the one it needs.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cli::Command;
use crate::commands::{context::WorkCmd, session::SessionCmd, stash::StashCmd};
use crate::error::{CliError, Result};
use crate::private::PrivateCmd;
use crate::state::DIR;

/// The lock file in `.leep`.
pub const LOCK_FILE: &str = "lock";
/// Who last took the lock, for the message of a command that waits; a
/// separate file, since Windows keeps others from reading a locked one.
pub const HOLDER_FILE: &str = "lock.holder";
/// Seconds to wait for the lock before giving up; `0` gives up at once.
pub const LOCK_WAIT_ENV: &str = "LEEP_LOCK_WAIT";
/// Long enough for a `status` to wait out a commit; short enough that an
/// agent behind a long `land` hears why rather than hanging.
pub const DEFAULT_WAIT: Duration = Duration::from_secs(10);
/// When to say that the command is waiting.
const SAY_AFTER: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Many readers at once, none while a writer holds it.
    Shared,
    Exclusive,
}

/// Held until dropped (or the process ends).
#[derive(Debug)]
pub struct WcLock {
    _file: Option<File>,
}

/// The lock `cmd` takes and the name it is known by in messages, or `None`
/// for a command that reads neither the working copy's files nor its state
/// in a way another command could cut in two. Exhaustive, so a new command
/// has to choose.
pub fn mode(cmd: &Command) -> Option<(Mode, &'static str)> {
    use Mode::{Exclusive as X, Shared as S};
    Some(match cmd {
        Command::Checkout(_) => (X, "checkout"),
        Command::Commit(_) => (X, "commit"),
        Command::Amend(_) => (X, "amend"),
        Command::Stash(a) => match &a.cmd {
            Some(StashCmd::List | StashCmd::Show(_)) => return None,
            _ => (X, "stash"),
        },
        Command::Restore(_) => (X, "restore"),
        Command::Apply(_) => (X, "apply"),
        Command::Resolve(_) => (X, "resolve"),
        Command::Reset(_) => (X, "reset"),
        Command::Merge(_) => (X, "merge"),
        Command::Rebase(_) => (X, "rebase"),
        Command::CherryPick(_) => (X, "cherry-pick"),
        Command::Revert(_) => (X, "revert"),
        Command::Land(_) => (X, "land"),
        Command::Sync(_) => (X, "sync"),
        Command::Switch(_) => (X, "switch"),
        Command::Bisect(_) => (X, "bisect"),
        Command::Config(a) if a.value.is_some() || a.unset => {
            if a.global {
                return None;
            }
            (X, "config")
        }
        Command::Private(a) => match a.cmd {
            Some(PrivateCmd::On { .. } | PrivateCmd::Off) => (X, "private"),
            None => return None,
        },
        Command::Session(SessionCmd::Start(_) | SessionCmd::Update(_) | SessionCmd::End(_)) => {
            (X, "session")
        }
        Command::Work(WorkCmd::Start(_)) => (X, "work start"),
        Command::Status => (S, "status"),
        Command::Diff(_) => (S, "diff"),
        // Server only, or reading no more of the state than its base.
        Command::Branch(_)
        | Command::Config(_)
        | Command::Session(_)
        | Command::Init(_)
        | Command::Keygen(_)
        | Command::Auth(_)
        | Command::Tag(_)
        | Command::Log(_)
        | Command::LastChange(_)
        | Command::Show(_)
        | Command::Cat(_)
        | Command::Search(_)
        | Command::Blame(_)
        | Command::Provenance(_)
        | Command::MergeBase(_)
        | Command::Refs
        | Command::Reflog(_)
        | Command::Undo(_)
        | Command::Review(_)
        | Command::Reviews(_)
        | Command::Checks(_)
        | Command::Who(_)
        | Command::Note(_)
        | Command::Watch(_)
        | Command::Context(_)
        | Command::Whoami
        | Command::Env(_)
        | Command::Completions(_)
        | Command::Agent(_)
        | Command::Cache(_)
        | Command::Upgrade(_) => return None,
    })
}

/// The root of the working copy at or above `start`, without reading its
/// state: the lock has to be held before the state is read.
pub fn root_of(start: &Path) -> Option<PathBuf> {
    let start = crate::paths::canonical(start).ok()?;
    start
        .ancestors()
        .find(|d| d.join(DIR).is_dir())
        .map(Path::to_path_buf)
}

/// The lock `cmd` needs on the working copy around the current directory,
/// if it needs one and is in a working copy.
pub fn for_command(cmd: &Command) -> Result<Option<WcLock>> {
    let Some((mode, what)) = mode(cmd) else {
        return Ok(None);
    };
    let Some(root) = std::env::current_dir().ok().and_then(|d| root_of(&d)) else {
        return Ok(None);
    };
    take(&root, mode, what, wait_from_env()?).map(Some)
}

/// The wait from [`LOCK_WAIT_ENV`], or [`DEFAULT_WAIT`].
pub fn wait_from_env() -> Result<Duration> {
    match std::env::var(LOCK_WAIT_ENV) {
        Err(_) => Ok(DEFAULT_WAIT),
        Ok(v) if v.trim().is_empty() => Ok(DEFAULT_WAIT),
        Ok(v) => crate::cli::parse_secs(v.trim())
            .map(Duration::from_secs)
            .map_err(|e| CliError::user(format!("{LOCK_WAIT_ENV}={v:?}: {e}"))),
    }
}

/// Take the lock of the working copy at `root`, waiting up to `wait`.
/// Where locks do not work (a file system without them, a `.leep` that
/// cannot be written), the command goes ahead unlocked, as before the
/// lock existed; its own writes, if any, then fail on their own.
pub fn take(root: &Path, mode: Mode, what: &str, wait: Duration) -> Result<WcLock> {
    let dir = root.join(DIR);
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE))
    {
        Ok(f) => f,
        Err(_) => return Ok(WcLock { _file: None }),
    };
    let deadline = Instant::now() + wait;
    let started = Instant::now();
    let mut said = false;
    loop {
        let tried = match mode {
            Mode::Shared => file.try_lock_shared(),
            Mode::Exclusive => file.try_lock(),
        };
        match tried {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                if !said && started.elapsed() >= SAY_AFTER {
                    eprintln!(
                        "waiting for another leep command in this working copy{}...",
                        holder(&dir).map(|h| format!(" ({h})")).unwrap_or_default()
                    );
                    said = true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => return Err(busy(root, &dir, what, wait)),
            Err(TryLockError::Error(_)) => return Ok(WcLock { _file: None }),
        }
    }
    if mode == Mode::Exclusive {
        let _ = write_holder(&dir, what);
    }
    Ok(WcLock { _file: Some(file) })
}

fn write_holder(dir: &Path, what: &str) -> std::io::Result<()> {
    let mut f = File::create(dir.join(HOLDER_FILE))?;
    writeln!(f, "leep {what}, pid {}", std::process::id())
}

fn holder(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(HOLDER_FILE)).ok()?;
    let line = text.lines().next()?.trim();
    (!line.is_empty() && line.len() < 200).then(|| line.to_string())
}

fn busy(root: &Path, dir: &Path, what: &str, wait: Duration) -> CliError {
    let by = holder(dir)
        .map(|h| format!(" (last taken by {h})"))
        .unwrap_or_default();
    CliError::conflict(format!(
        "`leep {what}` did not run: the working copy {} is in use by another leep \
         command{by}",
        root.display()
    ))
    .with_hint(format!(
        "nothing was changed; run it again once the other command has finished, or \
         wait longer with {LOCK_WAIT_ENV}=SECS (waited {}s). Two agents should each \
         use their own working copy",
        wait.as_secs()
    ))
    .retryable(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_share_and_a_writer_waits_for_them() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join(DIR)).unwrap();
        let zero = Duration::ZERO;
        let r1 = take(d.path(), Mode::Shared, "status", zero).unwrap();
        let r2 = take(d.path(), Mode::Shared, "diff", zero).unwrap();
        let e = take(d.path(), Mode::Exclusive, "commit", zero).unwrap_err();
        assert_eq!(e.exit_code(), crate::error::exit::CONFLICT);
        assert!(e.to_string().contains("`leep commit` did not run"), "{e}");
        drop((r1, r2));
        let w = take(d.path(), Mode::Exclusive, "commit", zero).unwrap();
        let e = take(d.path(), Mode::Shared, "status", zero).unwrap_err();
        assert!(e.to_string().contains("leep commit, pid"), "{e}");
        drop(w);
        take(d.path(), Mode::Shared, "status", zero).unwrap();
    }

    #[test]
    fn a_waiting_command_goes_ahead_when_the_holder_finishes() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join(DIR)).unwrap();
        let w = take(d.path(), Mode::Exclusive, "land", Duration::ZERO).unwrap();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(w);
        });
        take(d.path(), Mode::Exclusive, "commit", Duration::from_secs(30)).unwrap();
        t.join().unwrap();
    }

    #[test]
    fn the_root_is_found_without_reading_the_state() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join(DIR)).unwrap();
        fs::create_dir_all(d.path().join("a/b")).unwrap();
        let want = crate::paths::canonical(d.path()).unwrap();
        assert_eq!(root_of(&d.path().join("a/b")), Some(want));
    }
}

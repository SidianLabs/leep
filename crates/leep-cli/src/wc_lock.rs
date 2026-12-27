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
//! **One write under the shared lock.** `status` marks the commits left
//! behind that it found held (`commands::branch::left_for`) in
//! `.leep/state.json`. Beside it can run only another `status` or a
//! `diff`, never a command that holds the lock exclusive, so the state it
//! writes is the one it read plus its marks. The write goes through
//! [`crate::state::atomic_write`]: a temporary file named for the process,
//! made new, then renamed over the state whole, which replaces it on
//! Windows too (std opens files with delete sharing). Two such writes at
//! once can lose one's marks, and the next look asks again. A write that
//! fails is ignored, and the command says nothing and exits as it would.
//!
//! **Order.** The working copy lock is always taken before the cache lock
//! ([`crate::cache`]): a command takes it before its first use of the
//! cache, and `leep cache prune`, which holds the cache lock exclusive,
//! never takes a working copy lock. So neither ever waits for the other
//! while holding the one it needs.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::cli::Command;
use crate::commands::{
    bisect::BisectCmd, context::WorkCmd, env::EnvCmd, session::SessionCmd, stash::StashCmd,
};
use crate::error::{CliError, Result};
use crate::private::PrivateCmd;
use crate::state::DIR;

/// The lock file in `.leep`.
pub const LOCK_FILE: &str = "lock";
/// What the exclusive holder is (`leep switch, pid N`), for the message of
/// a command that waits; a separate file, since Windows keeps others from
/// reading a locked one. Named only while [`ALIVE_PREFIX`] proves it.
pub const HOLDER_FILE: &str = "lock.holder";
/// `lock.pid-N`: held exclusive by process N for exactly as long as it
/// holds the working copy lock exclusive. A waiter that cannot lock it knows
/// N is alive and holding; one it can lock was left by a killed process.
pub const ALIVE_PREFIX: &str = "lock.pid-";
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

/// A held lock, released when dropped (or when the process ends).
#[derive(Debug)]
pub struct WcLock {
    root: PathBuf,
    mode: Mode,
    what: &'static str,
    /// `None` where locks do not work: the command runs unlocked.
    file: Option<File>,
    /// With [`Mode::Exclusive`]: `lock.pid-N`, held.
    alive: Option<(File, PathBuf)>,
}

impl WcLock {
    /// Whether the lock is really held: `false` where locks do not work and
    /// the command goes ahead without one.
    pub fn is_held(&self) -> bool {
        self.file.is_some()
    }
}

impl Drop for WcLock {
    fn drop(&mut self) {
        if let Some((f, path)) = self.alive.take() {
            let dir = self.root.join(DIR);
            if holder_pid(&dir) == Some(std::process::id()) {
                let _ = fs::remove_file(dir.join(HOLDER_FILE));
            }
            drop(f);
            let _ = fs::remove_file(path);
        }
        // The main lock goes last, with the file.
        self.file.take();
    }
}

/// The lock this command holds, so [`release`] and [`unlocked`] can reach
/// it from deep inside a command.
static HELD: Mutex<Option<WcLock>> = Mutex::new(None);

/// Releases the command's lock when the command returns.
#[must_use]
pub struct Guard(());

impl Drop for Guard {
    fn drop(&mut self) {
        release();
    }
}

/// Give up the command's lock early: its reading or writing is done (a
/// `diff` about to start a pager, which may stay open for an hour).
pub fn release() {
    let held = HELD.lock().unwrap_or_else(|e| e.into_inner()).take();
    drop(held);
}

/// Whether this command holds its working copy's lock exclusive: it is
/// one that writes there.
pub fn held_exclusive() -> bool {
    HELD.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|l| l.mode == Mode::Exclusive)
}

/// Run `f` without the command's lock, then take it again (waiting as at
/// the start). For a command that runs another program which may run
/// `leep` in the same working copy (`bisect run`). The second value is the
/// error if the lock could not be taken again; the caller must then stop
/// without writing.
pub fn unlocked<T>(f: impl FnOnce() -> T) -> (T, Result<()>) {
    let held = HELD.lock().unwrap_or_else(|e| e.into_inner()).take();
    let Some(held) = held else {
        return (f(), Ok(()));
    };
    let (root, mode, what) = (held.root.clone(), held.mode, held.what);
    drop(held);
    let out = f();
    let again = wait_from_env().and_then(|wait| take(&root, mode, what, wait));
    match again {
        Ok(lock) => {
            *HELD.lock().unwrap_or_else(|e| e.into_inner()) = Some(lock);
            (out, Ok(()))
        }
        Err(e) => (out, Err(e)),
    }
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
        // Listing ages copies out, so only `show` reads alone.
        Command::Saved(a) => match &a.cmd {
            Some(crate::commands::saved::SavedCmd::Show(_)) => (S, "saved show"),
            _ => (X, "saved"),
        },
        Command::Apply(_) => (X, "apply"),
        Command::Resolve(_) => (X, "resolve"),
        Command::Reset(_) => (X, "reset"),
        Command::Merge(_) => (X, "merge"),
        Command::Rebase(_) => (X, "rebase"),
        Command::Restack(_) => (X, "restack"),
        Command::CherryPick(_) => (X, "cherry-pick"),
        Command::Revert(_) => (X, "revert"),
        // A check reads the state and saves nothing.
        Command::Land(a) if a.land.check => (S, "land --check"),
        Command::Land(_) => (X, "land"),
        Command::Sync(_) => (X, "sync"),
        Command::Switch(_) => (X, "switch"),
        Command::Bisect(c) => match c {
            BisectCmd::Log => (S, "bisect log"),
            _ => (X, "bisect"),
        },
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
        // `.leep/agent.json`, unless `LEEP_AGENT_ENV` names another file.
        Command::Env(a) => match a.cmd {
            Some(EnvCmd::Set(_) | EnvCmd::Unset(_)) => (X, "env"),
            Some(EnvCmd::Show | EnvCmd::Export) | None => return None,
        },
        // Makes a working copy that does not exist yet, like `init`. Run
        // inside another working copy it writes none of that one's state,
        // only a new folder among its files, so it takes no lock there:
        // it must not wait on, or block, that working copy's commands.
        Command::Clone(_) => return None,
        // Each part takes the locks it needs itself, one at a time and never
        // the one of the folder it runs in for long: `add` reads this working
        // copy (its config and base) and locks the origin only to list the
        // new folder; `list` looks at each folder without waiting; `remove`
        // locks the folder it deletes, then the origin to unlist it.
        Command::Workspace(_) => return None,
        Command::Status => (S, "status"),
        Command::Files(_) => (S, "files"),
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
/// The lock is held until the returned guard drops, or [`release`].
pub fn for_command(cmd: &Command) -> Result<Guard> {
    let Some((mode, what)) = mode(cmd) else {
        return Ok(Guard(()));
    };
    let Some(root) = std::env::current_dir().ok().and_then(|d| root_of(&d)) else {
        return Ok(Guard(()));
    };
    let lock = take(&root, mode, what, wait_from_env()?)?;
    *HELD.lock().unwrap_or_else(|e| e.into_inner()) = Some(lock);
    Ok(Guard(()))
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
pub fn take(root: &Path, mode: Mode, what: &'static str, wait: Duration) -> Result<WcLock> {
    crate::records::check_dir(root)?;
    let dir = root.join(DIR);
    let mut lock = WcLock {
        root: root.to_path_buf(),
        mode,
        what,
        file: None,
        alive: None,
    };
    let Ok(file) = open(&dir.join(LOCK_FILE)) else {
        return Ok(lock);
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
                        current_holder(&dir)
                            .map(|h| format!(" ({h})"))
                            .unwrap_or_default()
                    );
                    said = true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => return Err(busy(root, &dir, what, wait)),
            Err(TryLockError::Error(_)) => return Ok(lock),
        }
    }
    lock.file = Some(file);
    if mode == Mode::Exclusive {
        lock.alive = mark_alive(&dir, what);
    }
    Ok(lock)
}

fn open(path: &Path) -> std::io::Result<File> {
    crate::records::open_nofollow(
        path,
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false),
    )
}

/// Hold `lock.pid-N` and name this process in [`HOLDER_FILE`]; first
/// remove the `lock.pid-*` files of killed holders. Best effort: without
/// them a waiter names nobody.
fn mark_alive(dir: &Path, what: &str) -> Option<(File, PathBuf)> {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name();
            if !name.to_string_lossy().starts_with(ALIVE_PREFIX) {
                continue;
            }
            let stale = open(&e.path()).is_ok_and(|f| f.try_lock().is_ok());
            if stale {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    let pid = std::process::id();
    let path = dir.join(format!("{ALIVE_PREFIX}{pid}"));
    let f = open(&path).ok()?;
    f.try_lock().ok()?;
    let mut h = crate::records::open_nofollow(
        &dir.join(HOLDER_FILE),
        OpenOptions::new().write(true).create(true).truncate(true),
    )
    .ok()?;
    writeln!(h, "leep {what}, pid {pid}").ok()?;
    Some((f, path))
}

fn holder_text(dir: &Path) -> Option<String> {
    let text =
        String::from_utf8(crate::records::read_plain(&dir.join(HOLDER_FILE), Some(4096)).ok()?)
            .ok()?;
    let line = text.lines().next()?.trim();
    (!line.is_empty() && line.len() < 200).then(|| line.to_string())
}

fn holder_pid(dir: &Path) -> Option<u32> {
    holder_text(dir)?.rsplit_once(", pid ")?.1.parse().ok()
}

/// The exclusive holder, only when it provably holds the lock now: its
/// `lock.pid-N` is locked, which it is only while N is alive and holding.
/// A shared holder (a `status`) is never named.
fn current_holder(dir: &Path) -> Option<String> {
    let text = holder_text(dir)?;
    let pid = holder_pid(dir)?;
    let alive = open(&dir.join(format!("{ALIVE_PREFIX}{pid}"))).ok()?;
    match alive.try_lock() {
        Err(TryLockError::WouldBlock) => Some(text),
        _ => None,
    }
}

fn busy(root: &Path, dir: &Path, what: &str, wait: Duration) -> CliError {
    let by = current_holder(dir)
        .map(|h| format!(" ({h})"))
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
    fn only_a_holder_known_to_hold_it_now_is_named() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(DIR);
        fs::create_dir(&dir).unwrap();
        let zero = Duration::ZERO;
        // A killed writer leaves its files, but holds nothing.
        fs::write(dir.join(HOLDER_FILE), "leep land, pid 999999\n").unwrap();
        fs::write(dir.join(format!("{ALIVE_PREFIX}999999")), "").unwrap();
        let r = take(d.path(), Mode::Shared, "status", zero).unwrap();
        let e = take(d.path(), Mode::Exclusive, "commit", zero).unwrap_err();
        assert!(
            !e.to_string().contains("pid"),
            "a reader is never named: {e}"
        );
        drop(r);
        let w = take(d.path(), Mode::Exclusive, "commit", zero).unwrap();
        assert!(
            !dir.join(format!("{ALIVE_PREFIX}999999")).exists(),
            "the killed writer's file is cleared"
        );
        let e = take(d.path(), Mode::Exclusive, "sync", zero).unwrap_err();
        let me = format!("leep commit, pid {}", std::process::id());
        assert!(e.to_string().contains(&me), "{e}");
        drop(w);
        assert!(!dir.join(HOLDER_FILE).exists());
        let e = {
            let _r = take(d.path(), Mode::Shared, "diff", zero).unwrap();
            take(d.path(), Mode::Exclusive, "sync", zero).unwrap_err()
        };
        assert!(!e.to_string().contains("pid"), "{e}");
    }

    #[test]
    fn unlocked_lets_go_and_takes_the_lock_again() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join(DIR)).unwrap();
        let w = take(d.path(), Mode::Exclusive, "bisect", Duration::ZERO).unwrap();
        *HELD.lock().unwrap() = Some(w);
        let (inner, again) =
            unlocked(|| take(d.path(), Mode::Exclusive, "status", Duration::ZERO).map(drop));
        inner.unwrap();
        again.unwrap();
        assert!(take(d.path(), Mode::Shared, "status", Duration::ZERO).is_err());
        release();
        take(d.path(), Mode::Shared, "status", Duration::ZERO).unwrap();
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

    /// Re-pointing a working copy rewrites its config; showing it does not.
    #[test]
    fn config_server_takes_the_lock_to_set_it() {
        use clap::Parser;
        let mode_of = |args: &[&str]| {
            let cli = crate::cli::Cli::try_parse_from(
                std::iter::once("leep").chain(args.iter().copied()),
            )
            .unwrap();
            mode(&cli.command).map(|(m, _)| m)
        };
        assert_eq!(
            mode_of(&["config", "server", "https://h.example"]),
            Some(Mode::Exclusive)
        );
        assert_eq!(mode_of(&["config", "server"]), None);
    }
}

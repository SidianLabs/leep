//! The persisted agent environment: `.leep/agent.json` in a working copy
//! (or the file `LEEP_AGENT_ENV` names) holds the session key, the model and
//! where the token is, so an agent whose every shell command starts with a
//! fresh environment need not export `LEEP_AGENT_SESSION`, `LEEP_AGENT_MODEL`
//! and `LEEP_TOKEN` each time.
//!
//! Flags and environment variables still win over the file. The file holds
//! no secret: a token stays in a file of its own, owner-only and outside the
//! working copy (`leep env set --token-stdin` writes one under the user
//! config directory), and `agent.json` only names that file.

use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::error::{CliError, Result};
use crate::state::{atomic_write_mode, DIR};

/// The file's name inside `.leep/`.
pub const FILE: &str = "agent.json";
/// Names another file to use instead of the working copy's.
pub const PATH_ENV: &str = "LEEP_AGENT_ENV";
pub const SESSION_ENV: &str = "LEEP_AGENT_SESSION";
pub const MODEL_ENV: &str = "LEEP_AGENT_MODEL";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEnv {
    /// The agent session key (`agent.session` on commits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The agent model (`agent.model` on commits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// A file holding the token, owner-only and outside the working copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_file: Option<PathBuf>,
    /// The server the token is for, recorded when it was set (ADR 0139):
    /// it goes to no other. Absent in a file from before; inside a working
    /// copy the token then goes to the folder's own server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_server: Option<String>,
}

impl AgentEnv {
    pub fn is_empty(&self) -> bool {
        self == &AgentEnv::default()
    }

    /// The file's contents; a missing file is an empty environment.
    pub fn load(path: &Path) -> Result<AgentEnv> {
        match crate::records::read_plain(path, None) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| {
                CliError::user(format!("bad {}: {e}", path.display())).with_hint(format!(
                    "fix the JSON by hand, or remove it with `leep env unset` (or `rm {}`)",
                    path.display()
                ))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AgentEnv::default()),
            Err(e) => Err(CliError::user(format!(
                "cannot read {}: {e}",
                path.display()
            ))),
        }
    }

    /// Write the file, or remove it when nothing is left.
    pub fn save(&self, path: &Path) -> Result<()> {
        if self.is_empty() {
            return match fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            };
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        atomic_write_mode(path, &serde_json::to_vec_pretty(self)?, false)
    }
}

/// Where the agent environment file is for a command run in `cwd`: the file
/// `LEEP_AGENT_ENV` names, else `.leep/agent.json` of the working copy
/// around `cwd`, else none.
pub fn path_for(cwd: &Path, env: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = env.map(str::trim).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    cwd.ancestors()
        .find(|d| d.join(DIR).is_dir())
        .map(|d| d.join(DIR).join(FILE))
}

/// What `main` found before parsing the command line.
#[derive(Debug, Default)]
pub struct Loaded {
    pub path: Option<PathBuf>,
    pub env: AgentEnv,
    /// Which of `LEEP_AGENT_SESSION` and `LEEP_AGENT_MODEL` were set by the
    /// caller, before the file filled the others in.
    pub caller_session: bool,
    pub caller_model: bool,
    /// The file could not be read: said once, then ignored.
    pub problem: Option<String>,
}

static LOADED: OnceLock<Loaded> = OnceLock::new();

/// What [`apply`] loaded; empty when it never ran (tests, other callers).
pub fn loaded() -> &'static Loaded {
    LOADED.get_or_init(Loaded::default)
}

fn set(v: Option<String>) -> Option<String> {
    v.filter(|v| !v.trim().is_empty())
}

/// Read the agent environment and fill in `LEEP_AGENT_SESSION` and
/// `LEEP_AGENT_MODEL` where the caller left them unset, so every command
/// and flag that reads them sees the file's values. Called once from `main`,
/// before any thread starts. A file that cannot be read is reported once
/// on stderr and ignored, so it never stops a command.
pub fn apply() {
    let cwd = std::env::current_dir().ok();
    let path = cwd
        .as_deref()
        .and_then(|d| path_for(d, std::env::var(PATH_ENV).ok().as_deref()));
    let caller_session = set(std::env::var(SESSION_ENV).ok()).is_some();
    let caller_model = set(std::env::var(MODEL_ENV).ok()).is_some();
    let (env, problem) = match path.as_deref().map(AgentEnv::load) {
        Some(Ok(e)) => (e, None),
        Some(Err(e)) => (AgentEnv::default(), Some(e.to_string())),
        None => (AgentEnv::default(), None),
    };
    if let Some(p) = &problem {
        eprintln!("warning: {p}; ignoring the agent environment (`leep env` shows it)");
    }
    if !caller_session {
        if let Some(s) = set(env.session.clone()) {
            std::env::set_var(SESSION_ENV, s);
        }
    }
    if !caller_model {
        if let Some(m) = set(env.model.clone()) {
            std::env::set_var(MODEL_ENV, m);
        }
    }
    let _ = LOADED.set(Loaded {
        path,
        env,
        caller_session,
        caller_model,
        problem,
    });
}

/// The token the agent environment names, with its file. A file that is
/// missing, unreadable or readable by others is reported on stderr and
/// skipped, so the next source of a token gets its turn.
pub fn token() -> Option<(String, PathBuf)> {
    let file = loaded().env.token_file.clone()?;
    match read_token_file(&file) {
        Ok(t) => Some((t, file)),
        Err(e) => {
            eprintln!("warning: {e}");
            None
        }
    }
}

/// The most a token file may hold: a token is one short line.
pub const TOKEN_FILE_LIMIT: u64 = 4096;

/// The token in `file`: its first line, trimmed. Refuses a file others can
/// read, as `hosts.json` does.
pub fn read_token_file(file: &Path) -> Result<String> {
    // Checked before a byte is read: a regular file, small, and private.
    if let Ok(md) = fs::metadata(file) {
        if md.is_file() {
            check_private(file)?;
        }
    }
    let bytes = crate::records::read_regular(file, Some(TOKEN_FILE_LIMIT)).map_err(|e| {
        CliError::user(format!(
            "cannot read the agent token file {}: {e}",
            file.display()
        ))
        .with_hint("set it again with `leep env set --token-stdin`, or drop it with `leep env unset --token-file`")
    })?;
    let text = String::from_utf8_lossy(&bytes);
    let t = text.lines().next().unwrap_or("").trim().to_string();
    if t.is_empty() {
        return Err(CliError::user(format!(
            "the agent token file {} is empty",
            file.display()
        )));
    }
    Ok(t)
}

/// Refuse a token file whose permissions let others read it.
pub fn check_private(file: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(file)?.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(CliError::user(format!(
                "{}: permissions {:o} are too open for a token",
                file.display(),
                mode & 0o777
            ))
            .with_hint(format!("run `chmod 600 {}`", file.display())));
        }
    }
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}

/// The directory `leep env set --token-stdin` keeps tokens in.
pub fn token_dir() -> Option<PathBuf> {
    crate::identity::user_config_path().map(|p| p.with_file_name("agent-tokens"))
}

/// Store `token` in a new owner-only file under [`token_dir`], named after
/// `tag` (made safe for a file name), and answer its path.
pub fn store_token(tag: &str, token: &str) -> Result<PathBuf> {
    let dir = token_dir().ok_or_else(|| {
        CliError::user("cannot locate the user config directory; set XDG_CONFIG_HOME or HOME")
    })?;
    fs::create_dir_all(&dir)?;
    let mut name: String = tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    name.truncate(48);
    let mut b = [0u8; 4];
    getrandom::fill(&mut b).expect("the OS random source is available");
    let path = dir.join(format!("{name}-{}.token", hex::encode(b)));
    atomic_write_mode(&path, format!("{token}\n").as_bytes(), true)?;
    Ok(path)
}

/// Whether `file` is one [`store_token`] made, so dropping it may delete it.
pub fn is_stored_token(file: &Path) -> bool {
    token_dir().is_some_and(|d| file.parent() == Some(d.as_path()))
}

/// One token line from stdin.
pub fn read_stdin_token() -> Result<String> {
    let mut s = String::new();
    std::io::stdin().lock().read_line(&mut s)?;
    let t = s.trim().to_string();
    if t.is_empty() {
        return Err(CliError::user("no token on stdin").with_hint(
            "pipe it in: `leep auth token | leep env set --token-stdin`, or \
             `leep auth agent NAME | leep env set --token-stdin`",
        ));
    }
    if t.chars().any(char::is_whitespace) {
        return Err(CliError::user("a token is one word without spaces"));
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_env_var_names_the_file_else_the_working_copy_does() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("a").join("b");
        fs::create_dir_all(&sub).unwrap();
        assert_eq!(path_for(&sub, None), None);
        fs::create_dir(dir.path().join(DIR)).unwrap();
        assert_eq!(path_for(&sub, None), Some(dir.path().join(DIR).join(FILE)));
        assert_eq!(
            path_for(&sub, Some(" ")),
            Some(dir.path().join(DIR).join(FILE))
        );
        assert_eq!(
            path_for(&sub, Some("/x/env.json")),
            Some(PathBuf::from("/x/env.json"))
        );
    }

    #[test]
    fn the_file_round_trips_and_an_empty_one_goes_away() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".leep").join(FILE);
        assert!(AgentEnv::load(&p).unwrap().is_empty());
        let e = AgentEnv {
            session: Some("leep-1".into()),
            model: Some("m".into()),
            token_file: Some("/t".into()),
            token_server: Some("https://leep.example/r".into()),
        };
        e.save(&p).unwrap();
        assert_eq!(AgentEnv::load(&p).unwrap(), e);
        AgentEnv::default().save(&p).unwrap();
        assert!(!p.exists());
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "{").unwrap();
        let err = AgentEnv::load(&p).unwrap_err();
        assert!(err.hint().unwrap().contains("leep env unset"));
    }

    #[cfg(unix)]
    #[test]
    fn token_files_must_be_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("t");
        fs::write(&f, "tok-1\nignored\n").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
        let e = read_token_file(&f).unwrap_err();
        assert!(e.hint().unwrap().contains("chmod 600"), "{e}");
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_token_file(&f).unwrap(), "tok-1");
    }

    /// Only a small regular file is read: a FIFO, a device or a large file
    /// is refused at once instead of being waited on or read to the end.
    #[cfg(unix)]
    #[test]
    fn a_token_file_is_a_small_regular_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big");
        fs::write(&big, "x".repeat(TOKEN_FILE_LIMIT as usize + 1)).unwrap();
        fs::set_permissions(&big, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_token_file(&big).is_err());
        assert!(read_token_file(Path::new("/dev/zero")).is_err());
        let fifo = dir.path().join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_token_file(&fifo).is_err());
        // A link to a private regular file is the user's choice and is read.
        let f = dir.path().join("t");
        fs::write(&f, "tok-2\n").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("l");
        std::os::unix::fs::symlink(&f, &link).unwrap();
        assert_eq!(read_token_file(&link).unwrap(), "tok-2");
    }
}

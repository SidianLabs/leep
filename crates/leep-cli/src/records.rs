//! Checks on what a working copy's `.leep` holds, made when it is read.
//!
//! Whoever made the folder controls `.leep`, and that is not always leep:
//! an unpacked archive or a repository can carry one. So every repository
//! path it records must name a file inside the working copy, and every
//! file leep keeps there must be a plain file or directory, not a link to
//! somewhere else. A record that fails is refused with one line naming the
//! file and the field, before anything is written.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

use leep_core::RepoPath;

use crate::error::{CliError, Result};
use crate::state::DIR;

/// The files and directories leep keeps directly inside `.leep` under a
/// fixed name. A link at any of them is refused.
pub const KEPT: &[&str] = &[
    "config.json",
    "state.json",
    crate::agent_env::FILE,
    crate::wc_lock::LOCK_FILE,
    crate::wc_lock::HOLDER_FILE,
    "clock",
    "abort-progress",
    "bisect.json",
    crate::commands::reflog::UNDO_FILE,
    // Not `private.json`: anything there, a link too, is the mark that
    // keeps the checkout private, and `leep private off` removes it.
    crate::notices::FILE,
    crate::folder_session::FILE,
    crate::commands::workspace::LINK_FILE,
    crate::commands::workspace::LIST_FILE,
    "tmp",
    "saved",
];

/// The error for a record that does not hold what leep writes there.
pub fn refused(file: &str, field: &str, why: &str) -> CliError {
    CliError::user(format!(".leep/{file}: {field} {why}; nothing was changed"))
        .with_hint("this .leep was not written by leep, or is damaged: make a new working copy with `leep clone`")
}

/// A repository path read from `.leep/{file}`, field `field`: relative,
/// without `.` or `..`, no reserved name, and nothing a Windows path would
/// read as a drive, a share or a separator.
pub fn check_path(file: &str, field: &str, path: &str) -> Result<()> {
    check_path_where(file, field, path, cfg!(windows))
}

fn check_path_where(file: &str, field: &str, path: &str, windows: bool) -> Result<()> {
    let bad = |why: &str| {
        Err(refused(
            file,
            field,
            &format!(
                "names {}, which {why}",
                crate::fmt::one_line(&format!("{path:?}"))
            ),
        ))
    };
    if RepoPath::new(path).is_err() {
        return bad("is not a path inside the working copy");
    }
    // On Windows also `\`, `:` and device names, which would make a drive,
    // a share or a device of the path.
    if crate::state::check_repo_path(path, windows).is_err() {
        return bad("leep never writes");
    }
    Ok(())
}

/// Every path of `paths`, as [`check_path`].
pub fn check_paths<'a>(
    file: &str,
    field: &str,
    paths: impl IntoIterator<Item = &'a String>,
) -> Result<()> {
    paths
        .into_iter()
        .try_for_each(|p| check_path(file, field, p))
}

/// A sparse prefix: the root (`""`) or a path as [`check_path`].
pub fn check_prefix(file: &str, field: &str, prefix: &str) -> Result<()> {
    if prefix.is_empty() {
        return Ok(());
    }
    check_path(file, field, prefix)
}

/// Refuse a `.leep` that is not a plain directory, and a link at any of
/// the names leep keeps in it ([`KEPT`]). Nothing is read or written.
pub fn check_dir(root: &Path) -> Result<()> {
    let dir = root.join(DIR);
    match fs::symlink_metadata(&dir) {
        Ok(md) if md.file_type().is_symlink() => {
            return Err(refused_link(".leep", "the working copy's records"))
        }
        Ok(md) if !md.is_dir() => {
            return Err(CliError::user(format!(
                "{} is not a directory",
                dir.display()
            )))
        }
        Ok(_) => {}
        Err(e) => {
            return Err(CliError::user(format!(
                "cannot read {}: {e}",
                dir.display()
            )))
        }
    }
    for name in KEPT {
        if fs::symlink_metadata(dir.join(name)).is_ok_and(|md| md.file_type().is_symlink()) {
            return Err(refused_link(&format!(".leep/{name}"), "a file leep keeps"));
        }
    }
    Ok(())
}

fn refused_link(what: &str, is: &str) -> CliError {
    CliError::user(format!(
        "{what} is a link, and {is} is never one; nothing was changed"
    ))
    .with_hint("this .leep was not written by leep: make a new working copy with `leep clone`")
}

/// Open `path` without following a link at its last component, and
/// without waiting on a FIFO or a device.
pub fn open_nofollow(path: &Path, opts: &mut OpenOptions) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: open a link itself, refused below.
        opts.custom_flags(0x0020_0000);
    }
    let f = opts.open(path)?;
    let md = f.metadata()?;
    if md.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is a link", path.display()),
        ));
    }
    Ok(f)
}

/// The whole of the plain file at `path`, read without following a link:
/// anything but a regular file, or one over `limit` bytes, is an error.
pub fn read_plain(path: &Path, limit: Option<u64>) -> io::Result<Vec<u8>> {
    let f = open_nofollow(path, OpenOptions::new().read(true))?;
    read_open(f, path, limit)
}

/// [`read_plain`] that follows a link to the regular file it names: for a
/// file the user chose, such as a token file, which may be one.
pub fn read_regular(path: &Path, limit: Option<u64>) -> io::Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let f = opts.open(path)?;
    read_open(f, path, limit)
}

fn read_open(mut f: File, path: &Path, limit: Option<u64>) -> io::Result<Vec<u8>> {
    let md = f.metadata()?;
    if !md.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if let Some(max) = limit {
        if md.len() > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is larger than {max} bytes", path.display()),
            ));
        }
    }
    let mut buf = Vec::with_capacity(md.len() as usize);
    match limit {
        // A file that grows while it is read is cut at the limit.
        Some(max) => (&mut f).take(max + 1).read_to_end(&mut buf)?,
        None => f.read_to_end(&mut buf)?,
    };
    if limit.is_some_and(|max| buf.len() as u64 > max) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is larger than its limit", path.display()),
        ));
    }
    Ok(buf)
}

/// [`read_plain`], with a missing file as `None`.
pub fn read_plain_if_there(path: &Path, limit: Option<u64>) -> io::Result<Option<Vec<u8>>> {
    match read_plain(path, limit) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_inside_the_working_copy_pass_and_others_are_refused() {
        for ok in [
            "a.txt",
            "dir/sub/file",
            "with space/ünïcode ✓",
            "a..b",
            "...x",
            ".gitignore",
            "-dash",
        ] {
            assert!(
                check_path_where("state.json", "files", ok, false).is_ok(),
                "{ok}"
            );
            assert!(
                check_path_where("state.json", "files", ok, true).is_ok(),
                "{ok}"
            );
        }
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a/./b",
            "a//b",
            "a/",
            ".leep/config.json",
            "sub/.LEEP/state.json",
            ".git/config",
            "x\0y",
        ] {
            let e = check_path_where("state.json", "files", bad, false).unwrap_err();
            assert!(
                e.to_string().starts_with(".leep/state.json: files names "),
                "{e}"
            );
        }
        for bad_on_windows in [
            "C:/x",
            "C:x",
            "a\\..\\..\\x",
            "\\\\server\\share\\x",
            "con",
            "a/nul.txt",
        ] {
            assert!(
                check_path_where("state.json", "files", bad_on_windows, true).is_err(),
                "{bad_on_windows}"
            );
        }
    }

    #[test]
    fn the_root_is_a_prefix_and_an_escape_is_not() {
        assert!(check_prefix("config.json", "prefixes", "").is_ok());
        assert!(check_prefix("config.json", "prefixes", "src").is_ok());
        assert!(check_prefix("config.json", "prefixes", "/home").is_err());
        assert!(check_prefix("config.json", "prefixes", "..").is_err());
    }

    #[test]
    fn a_shown_path_stays_on_one_line() {
        let e = check_path("state.json", "files", "../a\nb").unwrap_err();
        assert!(!e.to_string().contains('\n'), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn links_in_and_at_the_records_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = d.path();
        fs::create_dir(root.join(DIR)).unwrap();
        assert!(check_dir(root).is_ok());
        for name in KEPT {
            let at = root.join(DIR).join(name);
            std::os::unix::fs::symlink(outside.path().join("x"), &at).unwrap();
            let e = check_dir(root).unwrap_err();
            assert!(
                e.to_string().contains(&format!(".leep/{name} is a link")),
                "{e}"
            );
            fs::remove_file(&at).unwrap();
        }
        fs::remove_dir(root.join(DIR)).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join(DIR)).unwrap();
        let e = check_dir(root).unwrap_err();
        assert!(e.to_string().starts_with(".leep is a link"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn a_plain_read_takes_only_a_regular_file_within_its_limit() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        fs::write(&f, "12345").unwrap();
        assert_eq!(read_plain(&f, Some(5)).unwrap(), b"12345");
        assert!(read_plain(&f, Some(4)).is_err());
        let link = d.path().join("l");
        std::os::unix::fs::symlink(&f, &link).unwrap();
        assert!(read_plain(&link, None).is_err());
        assert!(read_plain(d.path(), None).is_err());
        assert!(read_plain(Path::new("/dev/zero"), Some(10)).is_err());
        let fifo = d.path().join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // Returns at once instead of waiting for a writer.
        assert!(read_plain(&fifo, None).is_err());
        assert!(read_plain_if_there(&d.path().join("none"), None)
            .unwrap()
            .is_none());
    }
}

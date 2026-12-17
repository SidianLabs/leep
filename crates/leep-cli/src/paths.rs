//! Local paths as users see them.
//!
//! On Windows `fs::canonicalize` answers verbatim paths (`\\?\C:\work`,
//! `\\?\UNC\server\share\work`). They work, but they are not what anyone
//! typed, they leak into messages, and `C:\work\file` given on the command
//! line no longer starts with them. So every working-copy root is taken
//! through [`canonical`], which drops the verbatim prefix whenever the plain
//! form names the same file. Long paths keep working: the standard library
//! adds the prefix back itself for any path too long for the legacy API
//! when it calls Windows, so the plain form costs nothing there.

use std::io;
use std::path::{Path, PathBuf};

/// `fs::canonicalize`, then [`simplified`].
pub fn canonical(p: &Path) -> io::Result<PathBuf> {
    Ok(simplified(std::fs::canonicalize(p)?))
}

/// `p` without a verbatim prefix when the plain path means the same thing;
/// `p` itself otherwise, and on every system but Windows.
pub fn simplified(p: PathBuf) -> PathBuf {
    if !cfg!(windows) {
        return p;
    }
    match p.to_str().and_then(strip_verbatim) {
        Some(plain) => PathBuf::from(plain),
        None => p,
    }
}

/// The plain Win32 form of a verbatim path, or `None` when there is none
/// that names the same file: a device or volume GUID path, or a component
/// the Win32 layer would rewrite (`.`, `..`, a trailing dot or space, a
/// device name such as `nul`, a reserved character). Pure string work, so it
/// is tested on every system.
pub fn strip_verbatim(s: &str) -> Option<String> {
    let rest = s.strip_prefix(r"\\?\")?;
    let (plain, tail) = if let Some(unc) = rest.strip_prefix(r"UNC\") {
        // `\\?\UNC\server\share\...` is `\\server\share\...`.
        let mut parts = unc.splitn(3, '\\');
        let (server, share) = (parts.next()?, parts.next()?);
        if !plain_component(server) || !plain_component(share) {
            return None;
        }
        (format!(r"\\{unc}"), parts.next().unwrap_or(""))
    } else {
        let b = rest.as_bytes();
        if b.len() < 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' || b[2] != b'\\' {
            return None;
        }
        (rest.to_string(), &rest[3..])
    };
    if !tail.is_empty() && !tail.split('\\').all(plain_component) {
        return None;
    }
    Some(plain)
}

/// Whether Win32 path parsing leaves this component as it is.
fn plain_component(c: &str) -> bool {
    !c.is_empty()
        && c != "."
        && c != ".."
        && !c.ends_with(['.', ' '])
        && !c
            .chars()
            .any(|ch| ch < ' ' || matches!(ch, '<' | '>' | ':' | '"' | '/' | '|' | '?' | '*'))
        && !crate::state::windows_device(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_paths_lose_the_verbatim_prefix() {
        assert_eq!(
            strip_verbatim(r"\\?\C:\work\leep").as_deref(),
            Some(r"C:\work\leep")
        );
        assert_eq!(strip_verbatim(r"\\?\d:\").as_deref(), Some(r"d:\"));
        assert_eq!(
            strip_verbatim(r"\\?\C:\Users\Ann Lee\src\sidian-leep").as_deref(),
            Some(r"C:\Users\Ann Lee\src\sidian-leep")
        );
    }

    #[test]
    fn unc_paths_become_double_backslash() {
        assert_eq!(
            strip_verbatim(r"\\?\UNC\fileserver\share\repo").as_deref(),
            Some(r"\\fileserver\share\repo")
        );
        assert_eq!(
            strip_verbatim(r"\\?\UNC\fileserver\share").as_deref(),
            Some(r"\\fileserver\share")
        );
        assert_eq!(strip_verbatim(r"\\?\UNC\fileserver"), None);
    }

    #[test]
    fn paths_win32_would_rewrite_keep_the_prefix() {
        for keep in [
            r"\\?\C:\work\trailing.",
            r"\\?\C:\work\trailing ",
            r"\\?\C:\work\nul",
            r"\\?\C:\work\com1.txt",
            r"\\?\C:\work\..\x",
            r"\\?\C:\work\.\x",
            r"\\?\C:\work\a:b",
            r"\\?\C:\work\a/b",
            r"\\?\C:\work\\double",
            r"\\?\Volume{0b1c2d3e-0000-0000-0000-100000000000}\work",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\work",
            r"\\?\C:",
            r"\\?\UNC\server\con\x",
        ] {
            assert_eq!(strip_verbatim(keep), None, "{keep}");
        }
    }

    #[test]
    fn non_verbatim_paths_are_not_touched() {
        assert_eq!(strip_verbatim(r"C:\work"), None);
        assert_eq!(strip_verbatim(r"\\server\share"), None);
        assert_eq!(strip_verbatim("/home/ann/work"), None);
        assert_eq!(strip_verbatim(r"\\.\C:\work"), None);
    }

    #[test]
    fn long_paths_are_simplified_too() {
        // The standard library re-adds the prefix for long paths itself.
        let long = format!(r"\\?\C:\{}", ["segment"; 60].join(r"\"));
        let plain = strip_verbatim(&long).unwrap();
        assert!(plain.len() > 260 && plain.starts_with(r"C:\segment\"));
    }

    #[cfg(not(windows))]
    #[test]
    fn elsewhere_paths_pass_through() {
        let p = PathBuf::from(r"\\?\C:\work");
        assert_eq!(simplified(p.clone()), p);
    }

    #[cfg(windows)]
    #[test]
    fn canonical_paths_are_plain_and_long_ones_still_work() {
        let d = tempfile::tempdir().unwrap();
        let raw = std::fs::canonicalize(d.path()).unwrap();
        assert!(
            raw.to_string_lossy().starts_with(r"\\?\"),
            "{}",
            raw.display()
        );
        let plain = canonical(d.path()).unwrap();
        assert!(
            !plain.to_string_lossy().starts_with(r"\\?\"),
            "{}",
            plain.display()
        );
        assert_eq!(std::fs::canonicalize(&plain).unwrap(), raw);
        // Past the legacy 260-character limit, without any prefix of ours.
        let deep = plain.join(["a-segment-of-a-long-path"; 12].join("\\"));
        assert!(deep.as_os_str().len() > 300);
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("f.txt"), b"x").unwrap();
        assert_eq!(std::fs::read(deep.join("f.txt")).unwrap(), b"x");
    }
}

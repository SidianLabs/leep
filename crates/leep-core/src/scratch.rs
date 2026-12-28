//! Scratch folders no one else can have.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A new, empty folder `<prefix>-<pid>-<nanos>-<n>` in `parent`, made by
/// this call. The counter keeps folders apart within a process, where two
/// callers can read the same clock value; the clock keeps them apart across
/// processes that reuse an id; and a name that exists anyway is passed over,
/// never shared. On Unix only the owner may open it, since a scratch copy
/// can hold a whole metadata store. A missing `parent` is made first, as
/// TMPDIR may name a folder that does not exist yet.
pub fn create_scratch_dir(parent: &Path, prefix: &str) -> io::Result<PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    create_scratch_dir_at(parent, prefix, nanos)
}

/// [`create_scratch_dir`] with the clock value given, for tests.
pub fn create_scratch_dir_at(parent: &Path, prefix: &str, nanos: u128) -> io::Result<PathBuf> {
    std::fs::create_dir_all(parent)
        .map_err(|e| io::Error::new(e.kind(), format!("creating {}: {e}", parent.display())))?;
    let pid = std::process::id();
    for _ in 0..64 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("{prefix}-{pid}-{nanos}-{n}"));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("creating {}: {e}", dir.display()),
                ))
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("no free name for a {prefix} folder in {}", parent.display()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A parent folder of the test's own, removed at the end.
    struct Parent(PathBuf);

    impl Parent {
        fn new() -> Self {
            Parent(create_scratch_dir(&std::env::temp_dir(), "leep-scratch-test").unwrap())
        }
    }

    impl Drop for Parent {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn folders_made_at_one_clock_value_are_apart_and_new() {
        let parent = Parent::new();
        let a = create_scratch_dir_at(&parent.0, "t", 7).unwrap();
        let b = create_scratch_dir_at(&parent.0, "t", 7).unwrap();
        assert_ne!(a, b);
        assert!(a.is_dir() && b.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&a).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[test]
    fn a_taken_name_is_passed_over() {
        let parent = Parent::new();
        let pid = std::process::id();
        // Take the next names first, as another process could. Other tests
        // may take some of them meanwhile, which only moves the counter on.
        let next = NEXT.load(Ordering::Relaxed);
        for n in next..next + 8 {
            let taken = parent.0.join(format!("t-{pid}-7-{n}"));
            std::fs::create_dir(&taken).unwrap();
            std::fs::write(taken.join("mine"), b"x").unwrap();
        }
        let dir = create_scratch_dir_at(&parent.0, "t", 7).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "a taken one");
    }

    /// TMPDIR may name a folder that does not exist yet: it is made.
    #[test]
    fn a_missing_parent_is_made() {
        let parent = Parent::new();
        let gone = parent.0.join("gone").join("deeper");
        let dir = create_scratch_dir_at(&gone, "t", 7).unwrap();
        assert_eq!(dir.parent(), Some(gone.as_path()));
        assert!(dir.is_dir());
    }

    /// A parent that cannot be made is an error that names it.
    #[test]
    fn a_parent_that_cannot_be_made_is_named() {
        let parent = Parent::new();
        let file = parent.0.join("file");
        std::fs::write(&file, b"x").unwrap();
        let err = create_scratch_dir_at(&file.join("below"), "t", 7).unwrap_err();
        assert!(err.to_string().contains("below"), "{err}");
    }
}

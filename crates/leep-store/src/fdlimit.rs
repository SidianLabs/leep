//! The open-file limit. A file store keeps every published pack open
//! (`packset::Pack`), so the files it holds grow with the pack count, and
//! the usual soft limit of 1024 is reached by a repository of about a
//! thousand packs (a git/git import makes that many before its first
//! repack). The hard limit is usually far higher, so programs that open a
//! store raise the soft limit to it at start, as databases do.

/// Raise the soft open-file limit to the hard one, capped at 1 << 20.
/// Returns the soft limit before and after, or `None` off Linux (where the
/// servers run) or when the limit cannot be read. Never fails: a refused raise leaves
/// the limit as it was.
pub fn raise_open_file_limit() -> Option<(u64, u64)> {
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};
        const CAP: u64 = 1 << 20;
        let cur = getrlimit(Resource::Nofile);
        let before = cur.current?;
        let target = cur.maximum.unwrap_or(CAP).min(CAP);
        if target <= before {
            return Some((before, before));
        }
        let raised = setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(target),
                maximum: cur.maximum,
            },
        )
        .is_ok();
        Some((before, if raised { target } else { before }))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn raising_never_lowers_the_limit() {
        if let Some((before, after)) = super::raise_open_file_limit() {
            assert!(after >= before);
            // A second call finds it already raised.
            let (b2, a2) = super::raise_open_file_limit().unwrap();
            assert_eq!(b2, after);
            assert_eq!(a2, after);
        }
    }
}

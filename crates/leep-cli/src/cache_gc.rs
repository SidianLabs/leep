//! What is in the blob cache, and removing what no working copy needs
//! (`leep cache status`, `leep cache prune`).
//!
//! Prune deletes only regular files it recognizes inside the cache
//! directory: blobs (`xx/<62 hex>`), changesets (`changesets/xx/<62
//! hex>`), abandoned temporary files (`.tmp-*`, older than
//! [`TMP_GRACE`], or any with `--all`) and registry entries of working
//! copies that are gone. It
//! never follows a symbolic link and never removes a directory, so a
//! command writing into a shard at the same moment never loses it, and
//! nothing outside the cache, a working copy's files included, is touched.
//! It holds the cache's exclusive lock while it reads the working copies
//! and deletes ([`Cache::lock_exclusive`]).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use leep_core::{ChangesetId, Hash};
use serde::Serialize;

use crate::cache::{Cache, WORKTREES};
use crate::error::Result;
use crate::state::{State, DIR};

/// A temporary file younger than this may still be written by a process
/// that does not take the lock (an older `leep`, the MCP server). `--all`
/// takes them anyway: it is asked for when the disk is full, often of
/// temporaries a failed write left; such a writer fails that one write.
pub const TMP_GRACE: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Blob(Hash),
    Changeset(ChangesetId),
    Tmp,
}

#[derive(Clone, Debug)]
struct Entry {
    path: PathBuf,
    kind: Kind,
    size: u64,
    mtime: SystemTime,
}

impl Entry {
    fn age(&self, now: SystemTime) -> Duration {
        now.duration_since(self.mtime).unwrap_or_default()
    }
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The entries of one kind of shard tree: `root/xx/<62 hex>`.
fn scan_shards(root: &Path, changesets: bool, out: &mut Vec<Entry>) -> Result<()> {
    let top = match fs::read_dir(root) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for shard in top {
        let shard = shard?;
        let Some(prefix) = shard.file_name().to_str().map(str::to_string) else {
            continue;
        };
        // `file_type` does not follow links: a linked shard is skipped.
        if !is_hex(&prefix, 2) || !shard.file_type()?.is_dir() {
            continue;
        }
        for f in fs::read_dir(shard.path())? {
            let f = f?;
            let Some(name) = f.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !f.file_type()?.is_file() {
                continue;
            }
            let kind = if is_hex(&name, 62) {
                let hex = format!("{prefix}{name}");
                if changesets {
                    match hex.parse() {
                        Ok(id) => Kind::Changeset(id),
                        Err(_) => continue,
                    }
                } else {
                    match hex.parse() {
                        Ok(h) => Kind::Blob(h),
                        Err(_) => continue,
                    }
                }
            } else if name.starts_with(".tmp-") {
                Kind::Tmp
            } else {
                continue;
            };
            // A file removed since the listing is simply not counted.
            let Ok(md) = f.metadata() else { continue };
            out.push(Entry {
                path: f.path(),
                kind,
                size: md.len(),
                mtime: md.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            });
        }
    }
    Ok(())
}

fn scan(dir: &Path) -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    scan_shards(dir, false, &mut out)?;
    scan_shards(&dir.join("changesets"), true, &mut out)?;
    Ok(out)
}

/// A working copy named in `worktrees/`.
#[derive(Clone, Debug, Serialize)]
pub struct Known {
    pub root: PathBuf,
    /// `present`, `missing` (no `.leep` there any more) or `unreadable`
    /// (its state could not be read, so what it needs is unknown).
    pub status: &'static str,
    /// Files it has checked out, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<usize>,
    #[serde(skip)]
    entry: PathBuf,
    #[serde(skip)]
    entry_mtime: SystemTime,
    #[serde(skip)]
    state: Option<State>,
}

fn known(dir: &Path) -> Result<Vec<Known>> {
    let rd = match fs::read_dir(dir.join(WORKTREES)) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for e in rd {
        let e = e?;
        let name = e.file_name();
        if !name.to_str().is_some_and(|n| is_hex(n, 64)) || !e.file_type()?.is_file() {
            continue;
        }
        let (Ok(text), Ok(md)) = (fs::read_to_string(e.path()), e.metadata()) else {
            continue;
        };
        let root = PathBuf::from(text.trim_end_matches('\n'));
        let (status, state) = if !root.join(DIR).is_dir() {
            ("missing", None)
        } else {
            match crate::records::read_plain(&root.join(DIR).join("state.json"), None)
                .ok()
                .and_then(|b| serde_json::from_slice::<State>(&b).ok())
            {
                Some(s) => ("present", Some(s)),
                None => ("unreadable", None),
            }
        };
        out.push(Known {
            root,
            status,
            files: state.as_ref().map(|s| s.files.len()),
            entry: e.path(),
            entry_mtime: md.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            state,
        });
    }
    out.sort_by(|a, b| a.root.cmp(&b.root));
    Ok(out)
}

/// What the present working copies need: every file's content and their
/// base changesets.
struct Needed {
    blobs: HashSet<Hash>,
    changesets: HashSet<ChangesetId>,
}

impl Needed {
    fn of(known: &[Known]) -> Self {
        let mut n = Needed {
            blobs: HashSet::new(),
            changesets: HashSet::new(),
        };
        for s in known.iter().filter_map(|k| k.state.as_ref()) {
            n.blobs.extend(s.files.values().map(|f| f.content));
            n.changesets.extend(s.base);
        }
        n
    }

    fn holds(&self, k: &Kind) -> bool {
        match k {
            Kind::Blob(h) => self.blobs.contains(h),
            Kind::Changeset(id) => self.changesets.contains(id),
            Kind::Tmp => false,
        }
    }
}

/// `leep cache status`.
#[derive(Debug, Serialize)]
pub struct Status {
    pub dir: PathBuf,
    pub blobs: usize,
    pub changesets: usize,
    /// Abandoned or in-progress temporary files.
    pub temporary: usize,
    pub bytes: u64,
    /// Objects the present working copies need, and their size.
    pub needed: usize,
    pub needed_bytes: u64,
    pub working_copies: Vec<Known>,
}

pub fn status(cache: &Cache) -> Result<Status> {
    let entries = scan(cache.dir())?;
    let known = known(cache.dir())?;
    let needed = Needed::of(&known);
    let count = |f: fn(&Kind) -> bool| entries.iter().filter(|e| f(&e.kind)).count();
    let kept: Vec<&Entry> = entries.iter().filter(|e| needed.holds(&e.kind)).collect();
    Ok(Status {
        dir: cache.dir().to_path_buf(),
        blobs: count(|k| matches!(k, Kind::Blob(_))),
        changesets: count(|k| matches!(k, Kind::Changeset(_))),
        temporary: count(|k| matches!(k, Kind::Tmp)),
        bytes: entries.iter().map(|e| e.size).sum(),
        needed: kept.len(),
        needed_bytes: kept.iter().map(|e| e.size).sum(),
        working_copies: known,
    })
}

/// How `leep cache prune` chooses.
#[derive(Clone, Debug)]
pub struct PruneOptions {
    /// Remove objects no working copy needs that were last used at least
    /// this long ago.
    pub older_than: Duration,
    /// Then, while the cache is larger than this, remove the least recently
    /// used of the objects no working copy needs, whatever their age.
    pub max_size: Option<u64>,
    /// Remove every object, needed or not. Working copies keep their files;
    /// commands download what they need again.
    pub all: bool,
    pub dry_run: bool,
    /// How long to wait for other commands to finish with the cache.
    pub wait: Duration,
}

/// What `leep cache prune` did (or, with `dry_run`, would do).
#[derive(Debug, Default, Serialize)]
pub struct PruneReport {
    pub dry_run: bool,
    pub removed: usize,
    pub removed_bytes: u64,
    /// Objects that could not be removed (in use on Windows, permissions).
    pub failed: usize,
    pub remaining: usize,
    pub remaining_bytes: u64,
    /// Of the remaining objects, those working copies need.
    pub needed: usize,
    pub needed_bytes: u64,
    /// Registry entries of working copies that are gone, dropped.
    pub forgotten: usize,
    /// Working copies whose state could not be read: their objects were
    /// treated as unneeded.
    pub unreadable: Vec<PathBuf>,
    /// Set when `max_size` could not be met without removing needed objects.
    pub over_max_size: bool,
}

pub fn prune(cache: &Cache, opts: &PruneOptions) -> Result<PruneReport> {
    let _lock = cache.lock_exclusive(opts.wait)?;
    let now = SystemTime::now();
    let entries = scan(cache.dir())?;
    let known = known(cache.dir())?;
    let needed = Needed::of(&known);

    let mut doomed = vec![false; entries.len()];
    for (i, e) in entries.iter().enumerate() {
        doomed[i] = match e.kind {
            _ if opts.all => true,
            Kind::Tmp => e.age(now) >= TMP_GRACE,
            _ => !needed.holds(&e.kind) && e.age(now) >= opts.older_than,
        };
    }
    let total: u64 = entries.iter().map(|e| e.size).sum();
    let mut left: u64 = total
        - entries
            .iter()
            .zip(&doomed)
            .filter(|(_, d)| **d)
            .map(|(e, _)| e.size)
            .sum::<u64>();
    let mut over_max_size = false;
    if let Some(max) = opts.max_size {
        let mut lru: Vec<usize> = (0..entries.len())
            .filter(|&i| !doomed[i] && !needed.holds(&entries[i].kind))
            .collect();
        lru.sort_by_key(|&i| entries[i].mtime);
        for i in lru {
            if left <= max {
                break;
            }
            doomed[i] = true;
            left -= entries[i].size;
        }
        over_max_size = left > max;
    }

    let mut r = PruneReport {
        dry_run: opts.dry_run,
        over_max_size,
        ..Default::default()
    };
    for (e, doomed) in entries.iter().zip(doomed) {
        let gone = doomed
            && (opts.dry_run
                || match fs::remove_file(&e.path) {
                    Ok(()) => true,
                    Err(err) => err.kind() == std::io::ErrorKind::NotFound,
                });
        if matches!(e.kind, Kind::Tmp) {
            continue;
        }
        if gone {
            r.removed += 1;
            r.removed_bytes += e.size;
        } else {
            if doomed {
                r.failed += 1;
            }
            r.remaining += 1;
            r.remaining_bytes += e.size;
            if needed.holds(&e.kind) {
                r.needed += 1;
                r.needed_bytes += e.size;
            }
        }
    }
    for k in &known {
        match k.status {
            // Gone, and its entry not refreshed within the age limit: the
            // path may be on a disk that is not mounted, so an entry used
            // recently is kept (and objects of a copy unseen this long
            // would go by age anyway).
            "missing"
                if now.duration_since(k.entry_mtime).unwrap_or_default() >= opts.older_than =>
            {
                if opts.dry_run || fs::remove_file(&k.entry).is_ok() {
                    r.forgotten += 1;
                }
            }
            "unreadable" => r.unreadable.push(k.root.clone()),
            _ => {}
        }
    }
    Ok(r)
}

/// `n` bytes for people: `512 B`, `1.5 KiB`, `3.2 GiB`.
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64 / 1024.0;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

/// A `--max-size` value: bytes, or a number with K, M, G or T (powers of
/// 1024), optionally followed by `B` or `iB`.
pub fn parse_size(s: &str) -> std::result::Result<u64, String> {
    let t = s.trim();
    let lower = t.to_ascii_lowercase();
    let t = if lower.ends_with("ib") {
        &t[..t.len() - 2]
    } else if lower.ends_with('b') {
        &t[..t.len() - 1]
    } else {
        t
    };
    let (num, mul) = match t.char_indices().last() {
        Some((i, c)) if c.is_ascii_alphabetic() => {
            let mul: u64 = match c.to_ascii_uppercase() {
                'K' => 1 << 10,
                'M' => 1 << 20,
                'G' => 1 << 30,
                'T' => 1 << 40,
                _ => return Err(format!("{s:?} is no size: use K, M, G or T")),
            };
            (&t[..i], mul)
        }
        _ => (t, 1),
    };
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "{s:?} is no size: give bytes, or a whole number with K, M, G or T (500M, 10G)"
        ));
    }
    num.parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mul))
        .ok_or_else(|| format!("{s:?} is too large"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::FileState;
    use leep_core::FileKind;
    use std::fs::File;
    use std::sync::{Arc, Barrier};

    fn opts() -> PruneOptions {
        PruneOptions {
            older_than: Duration::ZERO,
            max_size: None,
            all: false,
            dry_run: false,
            wait: Duration::from_secs(5),
        }
    }

    fn age(path: &Path, by: Duration) {
        let f = File::options().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - by).unwrap();
    }

    /// A working copy at `root` whose state has `blobs` checked out.
    fn working_copy(cache: &Cache, root: &Path, blobs: &[&[u8]]) {
        let mut st = State::default();
        for (i, b) in blobs.iter().enumerate() {
            st.files.insert(
                format!("f{i}"),
                FileState::unverified(Hash::of_blob(b), FileKind::Regular, b.len() as u64),
            );
        }
        fs::create_dir_all(root.join(DIR)).unwrap();
        fs::write(
            root.join(DIR).join("state.json"),
            serde_json::to_vec(&st).unwrap(),
        )
        .unwrap();
        cache.register(root);
    }

    fn put(c: &Cache, data: &[u8]) -> Hash {
        let h = Hash::of_blob(data);
        c.put(&h, data).unwrap();
        h
    }

    #[test]
    fn prune_keeps_what_working_copies_need_and_drops_old_rest() {
        let dir = tempfile::tempdir().unwrap();
        let wc = tempfile::tempdir().unwrap();
        let c = Cache::new(dir.path().join("objects"));
        let needed = put(&c, b"needed");
        let old = put(&c, b"old");
        let fresh = put(&c, b"fresh");
        working_copy(&c, wc.path(), &[b"needed"]);
        fs::write(wc.path().join("f0"), b"needed").unwrap();
        for h in [needed, old] {
            age(&c.path(&h), Duration::from_secs(30 * 86_400));
        }

        let o = PruneOptions {
            older_than: Duration::from_secs(14 * 86_400),
            ..opts()
        };
        let dry = prune(
            &c,
            &PruneOptions {
                dry_run: true,
                ..o.clone()
            },
        )
        .unwrap();
        assert_eq!((dry.removed, dry.remaining), (1, 2));
        assert!(c.path(&old).exists(), "dry run removed something");

        let r = prune(&c, &o).unwrap();
        assert_eq!((r.removed, r.remaining, r.needed), (1, 2, 1));
        assert!(!c.path(&old).exists());
        assert!(c.path(&needed).exists() && c.path(&fresh).exists());
        // The working copy's own files are never touched.
        assert_eq!(fs::read(wc.path().join("f0")).unwrap(), b"needed");

        let s = status(&c).unwrap();
        assert_eq!((s.blobs, s.needed), (2, 1));
        assert_eq!(s.working_copies.len(), 1);
        assert_eq!(s.working_copies[0].status, "present");
    }

    #[test]
    fn max_size_drops_least_recently_used_unneeded_first() {
        let dir = tempfile::tempdir().unwrap();
        let wc = tempfile::tempdir().unwrap();
        let c = Cache::new(dir.path());
        let a = put(&c, &[b'a'; 100]);
        let b = put(&c, &[b'b'; 100]);
        let n = put(&c, &[b'n'; 100]);
        working_copy(&c, wc.path(), &[&[b'n'; 100]]);
        age(&c.path(&a), Duration::from_secs(3 * 86_400));
        age(&c.path(&b), Duration::from_secs(86_400));
        age(&c.path(&n), Duration::from_secs(9 * 86_400));
        let o = PruneOptions {
            older_than: Duration::from_secs(365 * 86_400),
            max_size: Some(200),
            ..opts()
        };
        let r = prune(&c, &o).unwrap();
        assert_eq!(r.removed, 1);
        assert!(!c.path(&a).exists(), "the least recently used goes first");
        assert!(c.path(&b).exists() && c.path(&n).exists());
        assert!(!r.over_max_size);
        // Only the needed one is left to drop: the cap cannot be met.
        let r = prune(
            &c,
            &PruneOptions {
                max_size: Some(50),
                ..o
            },
        )
        .unwrap();
        assert!(c.path(&n).exists() && !c.path(&b).exists());
        assert!(r.over_max_size);
    }

    #[test]
    fn all_empties_the_cache_temporaries_too_but_keeps_the_registry() {
        let dir = tempfile::tempdir().unwrap();
        let wc = tempfile::tempdir().unwrap();
        let c = Cache::new(dir.path());
        let h = put(&c, b"x");
        working_copy(&c, wc.path(), &[b"x"]);
        let shard = c.path(&h).parent().unwrap().to_path_buf();
        let (fresh, stale) = (shard.join(".tmp-1-0"), shard.join(".tmp-1-1"));
        fs::write(&fresh, b"in progress").unwrap();
        fs::write(&stale, b"abandoned").unwrap();
        age(&stale, Duration::from_secs(2 * 3600));
        // Not ours: left alone even though it sits in a shard.
        let foreign = shard.join("notes.txt");
        fs::write(&foreign, b"mine").unwrap();

        let r = prune(
            &c,
            &PruneOptions {
                all: true,
                ..opts()
            },
        )
        .unwrap();
        assert_eq!((r.removed, r.remaining), (1, 0));
        assert!(!c.path(&h).exists() && !stale.exists() && !fresh.exists());
        assert!(foreign.exists() && shard.is_dir());
        assert_eq!(status(&c).unwrap().working_copies.len(), 1);
    }

    #[test]
    fn missing_working_copies_are_forgotten_only_after_the_age_limit() {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::new(dir.path());
        let gone = dir.path().join("no-such-copy");
        c.register(&gone);
        let week = Duration::from_secs(7 * 86_400);
        let o = PruneOptions {
            older_than: week,
            ..opts()
        };
        assert_eq!(prune(&c, &o).unwrap().forgotten, 0);
        let s = status(&c).unwrap();
        assert_eq!(s.working_copies[0].status, "missing");
        let entry = dir
            .path()
            .join(WORKTREES)
            .join(Hash::of_blob(gone.to_str().unwrap().as_bytes()).to_hex());
        age(&entry, 2 * week);
        assert_eq!(prune(&c, &o).unwrap().forgotten, 1);
        assert!(status(&c).unwrap().working_copies.is_empty());
    }

    #[test]
    fn unreadable_state_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let wc = tempfile::tempdir().unwrap();
        let c = Cache::new(dir.path());
        fs::create_dir_all(wc.path().join(DIR)).unwrap();
        fs::write(wc.path().join(DIR).join("state.json"), b"{not json").unwrap();
        c.register(wc.path());
        let r = prune(&c, &opts()).unwrap();
        assert_eq!(r.unreadable, vec![wc.path().to_path_buf()]);
    }

    #[test]
    fn a_read_refreshes_last_use() {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::new(dir.path());
        let h = put(&c, b"used");
        age(&c.path(&h), Duration::from_secs(30 * 86_400));
        assert!(c.get(&h).is_some());
        let o = PruneOptions {
            older_than: Duration::from_secs(86_400),
            ..opts()
        };
        assert_eq!(prune(&c, &o).unwrap().removed, 0);
        assert!(c.path(&h).exists());
    }

    /// A command holding the cache (between fetching an object and reading
    /// it) makes prune wait; prune gives up after `wait` and removes nothing.
    #[test]
    fn prune_waits_for_commands_holding_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let held = Cache::new(dir.path()).holding();
        let h = put(&held, b"fetched");
        let pruner = Cache::new(dir.path());
        let quick = PruneOptions {
            all: true,
            wait: Duration::from_millis(300),
            ..opts()
        };
        let err = prune(&pruner, &quick).unwrap_err();
        assert!(err.to_string().contains("in use"), "{err}");
        assert!(held.get(&h).is_some(), "removed while held");

        // Released while prune waits: it goes ahead.
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(held);
        });
        let r = prune(
            &pruner,
            &PruneOptions {
                wait: Duration::from_secs(10),
                ..quick
            },
        )
        .unwrap();
        release.join().unwrap();
        assert_eq!(r.removed, 1);
    }

    /// Commands fetching and then reading objects while `prune --all` runs
    /// over and over: every object a command put is still there when the
    /// same command reads it.
    #[test]
    fn concurrent_commands_never_lose_an_object_mid_use() {
        let dir = Arc::new(tempfile::tempdir().unwrap());
        let workers = 4;
        let start = Arc::new(Barrier::new(workers + 1));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handles = Vec::new();
        for w in 0..workers {
            let (dir, start) = (dir.clone(), start.clone());
            handles.push(std::thread::spawn(move || {
                start.wait();
                for round in 0..40 {
                    // One "command": its own holding cache, dropped at the end.
                    let c = Cache::new(dir.path()).holding();
                    let blobs: Vec<Vec<u8>> = (0..8)
                        .map(|i| format!("w{w} r{round} b{i}").into_bytes())
                        .collect();
                    for b in &blobs {
                        c.put(&Hash::of_blob(b), b).unwrap();
                    }
                    std::thread::yield_now();
                    for b in &blobs {
                        assert_eq!(
                            c.get(&Hash::of_blob(b)).as_deref(),
                            Some(&b[..]),
                            "object vanished mid-command"
                        );
                    }
                }
            }));
        }
        let pruner = {
            let (dir, start, stop) = (dir.clone(), start.clone(), stop.clone());
            std::thread::spawn(move || {
                start.wait();
                let c = Cache::new(dir.path());
                let mut removed = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let o = PruneOptions {
                        all: true,
                        wait: Duration::from_secs(30),
                        ..opts()
                    };
                    removed += prune(&c, &o).unwrap().removed;
                }
                removed
            })
        };
        for h in handles {
            h.join().unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        pruner.join().unwrap();
    }

    #[test]
    fn sizes_parse() {
        assert_eq!(parse_size("0"), Ok(0));
        assert_eq!(parse_size("512"), Ok(512));
        assert_eq!(parse_size("500M"), Ok(500 << 20));
        assert_eq!(parse_size("10G"), Ok(10 << 30));
        assert_eq!(parse_size("10GiB"), Ok(10 << 30));
        assert_eq!(parse_size("2kb"), Ok(2048));
        assert_eq!(parse_size("1T"), Ok(1 << 40));
        for bad in ["", "G", "1.5G", "-1", "10X", "ten"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(3 << 30), "3.0 GiB");
    }
}

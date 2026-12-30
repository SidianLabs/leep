//! Retention of blob trigram rows (ADR 0102).
//!
//! A blob's row is a pure function of the blob, so a row no search needs
//! soon is only bytes. A pass deletes the `blob-trigrams-v2` rows (and the
//! retired `blob-trigrams-v1` rows) of blobs that no ref head has held for
//! `keep`: the blobs below every head current now or at any time in that
//! window, which the ref log names (a move's old and new heads), are live,
//! and every other row is deleted. A search that needs a deleted row
//! derives it again on its first probe.
//!
//! Safe beside lands, the warmer and searches without coordinating with
//! them:
//!
//! - **A head that appears during the pass.** Before each delete the pass
//!   checks whether the ref log moved, and if so the blobs of any new head
//!   join the live set first. It checks again after the delete, and a
//!   deleted row a head that appeared meanwhile holds is derived again at
//!   once; a restore that fails is retried by the next pass before anything
//!   else. A head that appears after that check is derived by the warmer
//!   after the delete took effect, and a derivation computes every missing
//!   row of the directories it derives.
//! - **A head whose directory filters are stored but whose blob rows are
//!   not** (a branch or revert to content older than `keep`, a rollback, a
//!   restarted process that lost a pending restore) is found by the
//!   backfill: each pass walks the current heads' tree nodes it has not
//!   checked yet, asks which of their blobs lack a row (keys only) and
//!   derives a bounded number of them.
//! - **A head whose directory filters are not stored** (a filter removed
//!   at rest, a warmer that never reached it) has them derived by the same
//!   walk when [`RetentionOptions::filters`] is set: a node whose filter is
//!   missing is derived as the warmer derives it, which stores its whole
//!   subtree's filters and missing rows. A stored filter means its whole
//!   subtree is stored, so only roots, and the children of a node whose
//!   derivation failed, are asked about. A derivation that fails (a blob
//!   that cannot be read) is counted and warned about once a pass, leaves
//!   the backfill unfinished for the next pass, and never stops the
//!   deletes.
//! - **A filter missing below a stored one** (a derivation that stored a
//!   parent over a child an expiry at rest removed a moment later, ADR
//!   0109): once this process removed filters, the next backfill checks
//!   every node again, asking the non-roots for keys only, and derives a
//!   missing one with its subtree. Another server's removals are found by
//!   the daily full check.
//! - **Directory filters no head in the window holds** are deleted here,
//!   root first, only under `--derived-segments off`
//!   ([`RetentionOptions::expire_filters`]); otherwise the derived segment
//!   pass removes them (ADR 0109).
//! - **Keyframes** (`blob-trigrams-keyframe-v2`) are never deleted here: a
//!   live patch may stand on the keyframe of a blob no head holds.
//!
//! Memory: liveness is a Bloom filter over the window's blobs (a false
//! positive only keeps a row), about 1.2 to 2.5 bytes a blob; the tree
//! nodes walked are held exactly, since skipping a node would miss its
//! blobs. The walks never fill the shared node cache.
//!
//! Nothing here is on the land path: the server runs passes in the index
//! lane (`leep-server`, `search_retention`).

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use leep_core::{ChangesetId, Error, FileKind, Hash, LeaseKey, Result, TreeEntry, TreeNode};

use super::filter_expiry::{self, Held};
use super::index::{
    keyframe_cache_key, Counters, BLOB_KIND, KEYFRAME_KIND, RETIRED_BLOB_KIND, TREE_KIND,
};
use super::tree_reads::TreeReads;
use super::trigram::{BlobRow, TreeRow};
use crate::gc_lease::{self, GcLease};
use crate::Repo;

/// How long a blob's row outlives the last head that held it by default:
/// two weeks, so revisions of the last two weekly cycles (open reviews,
/// the bases agents branch from, last week's release) search as fast as
/// heads.
pub const DEFAULT_KEEP: Duration = Duration::from_secs(14 * 24 * 3600);

/// How far early a ref log entry may be stamped and still count, by
/// default (`--search-retention-skew`): servers stamp entries by their own
/// clocks, so this must stay above the real skew between them. The window
/// edge of retention and of the `content-v1` segment seal both use it.
pub const DEFAULT_SKEW: Duration = Duration::from_secs(300);

/// Ref log entries one read asks for.
const REF_LOG_PAGE: usize = 256;
/// Changesets whose root trees, or roots whose filters, one read asks for.
const KEY_BATCH: usize = 1024;
/// A pass runs at least this often even when nothing moved, so heads that
/// left the window have their rows deleted.
const FORCE_EVERY: Duration = Duration::from_secs(24 * 3600);
/// Tree nodes the backfill remembers as checked; past it, it forgets them
/// all and checks again (a full walk of the current heads).
const VERIFIED_CAP: usize = 1 << 20;
/// Directory filters one read asks for when the backfill checks that they
/// resolve: a dense one is 64 KiB.
const FILTER_READS: usize = 64;
/// Attempts at deriving a deleted row again before leaving it to the next
/// pass.
const RESTORE_TRIES: usize = 3;

/// The store-wide lease a pass holds, so one server at a time runs it.
pub fn lease_key() -> LeaseKey {
    LeaseKey {
        scope: "maintenance".into(),
        repo_id: 0,
        name: "search-retention".into(),
        shard: 0,
    }
}

/// One pass under [`lease_key`]'s lease, at `now` (Unix seconds); `None`
/// when another server holds it.
pub async fn retention_pass(
    repo: &Repo,
    opts: &RetentionOptions,
    now: i64,
    state: &mut RetentionState,
) -> Result<Option<RetentionReport>> {
    let lease = match GcLease::acquire_key(repo.meta(), lease_key(), "search-retention").await {
        Ok(lease) => lease,
        Err(Error::Conflict(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let checker = lease.as_ref().map(GcLease::checker);
    let result = repo
        .retire_search_rows(opts, now, state, move || {
            checker.as_ref().map_or(Ok(()), |c| c())
        })
        .await;
    gc_lease::release(lease, result).await.map(Some)
}

/// Whether dropping `kinds` must exclude the retention pass: it derives
/// directory filters and blob rows, and a drop of the search index's kinds
/// racing that derivation could leave a filter over rows the drop removed
/// (ADR 0058, "A drop must not race derivation").
pub fn drop_excludes_retention(kinds: &[&str]) -> bool {
    kinds.iter().any(|k| {
        crate::indexing::IndexGroup::of_kind(k) == Some(crate::indexing::IndexGroup::Search)
    })
}

/// The job a drop holds [`lease_key`]'s lease as.
pub const DROP_JOB: &str = "repair-drop";

/// [`lease_key`]'s lease, held by a drop of search kinds so no retention
/// pass derives beside it. A pass holding it is refused (`Conflict`), not
/// waited for; a holder that lapsed may still have a write in flight, which
/// [`DropFence::wait`] lets land first.
pub struct DropFence {
    lease: Option<GcLease>,
    had_holder: bool,
    /// On tokio's clock, as the sleeps it is measured against.
    taken: tokio::time::Instant,
}

impl DropFence {
    /// Take the lease for `job`. A store without leases runs unguarded.
    pub async fn take(repo: &Repo, job: &str) -> Result<DropFence> {
        let meta = repo.meta();
        let had_holder = meta.supports_leases()
            && meta
                .lease(&lease_key(), gc_lease::timing())
                .await?
                .is_some();
        let lease = match GcLease::acquire_key(meta, lease_key(), job).await {
            Ok(l) => l,
            Err(Error::Conflict(e)) => {
                // The holder publishes its job: another drop, or a pass.
                let other = meta
                    .lease(&lease_key(), gc_lease::timing())
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|l| l.meta == DROP_JOB);
                return Err(Error::Conflict(if other {
                    format!(
                        "another repair drop holds the search retention lease ({e}); \
                         run the drop again once it ends"
                    )
                } else {
                    format!(
                        "a search retention pass is running ({e}); run the drop again once it ends"
                    )
                }));
            }
            Err(e) => return Err(e),
        };
        Ok(DropFence {
            lease,
            had_holder,
            taken: tokio::time::Instant::now(),
        })
    }

    /// Wait until `fence` has passed since the lease was taken, if anyone
    /// held it before: a former holder's flush may still be in flight. Time
    /// spent meanwhile (the index leases' own fence) counts.
    pub async fn wait(&self, fence: Duration, say: &(dyn Fn(&str) + Send + Sync)) {
        let left = fence.saturating_sub(self.taken.elapsed());
        if self.had_holder && self.lease.is_some() && !left.is_zero() {
            say(&format!(
                "holding the search retention lease; waiting {}s for a former holder's writes",
                left.as_secs()
            ));
            tokio::time::sleep(left).await;
        }
    }

    /// `Err` once the lease may have passed to a retention pass.
    pub fn check(&self) -> Result<()> {
        gc_lease::check(&self.lease)
    }

    /// Give the lease up.
    pub async fn release(self) -> Result<()> {
        gc_lease::release(self.lease, Ok(())).await
    }
}

/// How a pass runs.
#[derive(Clone, Debug)]
pub struct RetentionOptions {
    /// Rows of blobs no head has held for this long are deleted.
    pub keep: Duration,
    /// Keys listed per read, and the most deleted per statement.
    pub batch: usize,
    /// Rest after each delete, as a multiple of how long its batch took
    /// (listing, checking and deleting), so the pass keeps the database
    /// busy a bounded share of the time.
    pub rest_factor: u32,
    /// Ref log entries are read this far past the window's start: servers
    /// stamp them by their own clocks, so an entry stamped this much early
    /// still counts. Only the window's edge depends on it; current heads
    /// come from the refs themselves.
    pub skew: Duration,
    /// Most missing blob rows the backfill derives in one pass.
    pub backfill_rows: usize,
    /// Whether the backfill also derives the current heads' missing
    /// directory filters. Set only where a warmer derives filters (the
    /// server's `--warm-search` with warming on): elsewhere heads are
    /// expected to lack them, and a pass would build every head's.
    pub filters: bool,
    /// Delete the rows of directory filters no head in the window holds,
    /// root first, at most once per this long (ADR 0109): set where no
    /// derived segment pass does it (`--derived-segments off`). `None`:
    /// they stay.
    pub expire_filters: Option<Duration>,
}

impl Default for RetentionOptions {
    fn default() -> Self {
        RetentionOptions {
            keep: DEFAULT_KEEP,
            batch: 500,
            rest_factor: 3,
            skew: DEFAULT_SKEW,
            backfill_rows: 4096,
            filters: false,
            expire_filters: None,
        }
    }
}

/// What a server keeps from one pass to the next.
#[derive(Default)]
pub struct RetentionState {
    /// The newest ref log entry when the last pass that ran to the end
    /// started, whether or not its backfill finished (`backfilled` says).
    last_seq: Option<u64>,
    /// Rows that pass deleted.
    last_deleted: u64,
    /// When that pass ended.
    last_full: Option<Instant>,
    /// Deleted rows a head holds whose restore failed: derived again first.
    pending: Vec<Hash>,
    /// Tree nodes whose files all had rows when the backfill looked.
    verified: HashSet<Hash>,
    /// When `verified` was last cleared: it is cleared every
    /// [`FORCE_EVERY`], so rows removed since are found again.
    verified_since: Option<Instant>,
    /// Whether the last backfill checked every current head to the end.
    backfilled: bool,
    /// [`Repo::filter_expiries`] when `verified` was last cleared for it.
    expiries_seen: u64,
    /// When filter rows were last expired, or the first pass ran.
    filters_at: Option<Instant>,
}

impl RetentionState {
    /// The state a day later: the next pass runs, and checks every node
    /// again.
    #[cfg(test)]
    pub(crate) fn as_if_a_day_passed(&mut self) {
        self.last_full = None;
        self.verified_since = None;
        self.filters_at = None;
    }

    /// Whether the last backfill finished, so a quiet next pass may skip.
    #[cfg(test)]
    pub(crate) fn backfilled(&self) -> bool {
        self.backfilled
    }
}

/// What one pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct RetentionReport {
    /// Nothing moved and the last pass deleted nothing: skipped.
    pub skipped: bool,
    /// Heads whose blobs are live: current, or current within the window.
    pub heads: usize,
    /// Distinct tree nodes walked, and blob entries added to the live
    /// filter.
    pub trees: usize,
    pub live_blobs: usize,
    /// Rows listed, of both kinds.
    pub examined: u64,
    /// Rows deleted, of both kinds.
    pub deleted: u64,
    /// Deleted rows derived again because a head that appeared during the
    /// pass holds their blobs, or left pending by an earlier pass.
    pub restored: u64,
    /// Missing rows of current heads' blobs the backfill derived.
    pub backfilled: u64,
    /// Missing directory filters of current heads the backfill derived.
    pub filters: u64,
    /// Rows and filters the backfill could not derive (a blob that cannot
    /// be read): left to the next pass, which tries them again.
    pub backfill_failed: u64,
    /// Rows of directory filters no head in the window holds, deleted root
    /// first ([`RetentionOptions::expire_filters`]).
    pub filters_expired: u64,
}

/// What one backfill derived, and what it could not.
struct Backfill {
    rows: u64,
    filters: u64,
    failed: u64,
}

/// Derivations a backfill could not do (blob rows and filters), and the
/// first error, for its one warning.
#[derive(Default)]
struct Failures {
    n: u64,
    rows: u64,
    filters: u64,
    first: Option<String>,
}

impl Failures {
    fn add(&mut self, kind: &str, e: &Error) {
        self.n += 1;
        if kind == TREE_KIND {
            self.filters += 1;
        } else {
            self.rows += 1;
        }
        if self.first.is_none() {
            self.first = Some(e.to_string());
        }
    }
}

/// What a pass asks before each delete and each write: the server's lease
/// check. An error stops the pass.
pub type Check = Arc<dyn Fn() -> Result<()> + Send + Sync>;

/// The backfill's filter derivations write only while the pass's lease is
/// held (`check`) and its row budget lasts: asked before every flush, so a
/// holder that lost the lease to a `repair drop` stops before it writes a
/// filter over rows the drop removed (ADR 0058), and one large subtree
/// cannot hold the deletes up.
struct BackfillGuard {
    check: Check,
    /// Rows the filter derivations wrote.
    c: Arc<Counters>,
    /// Blob rows the backfill wrote itself.
    direct: AtomicU64,
    budget: u64,
    /// Whether a flush was refused for the budget.
    over: AtomicBool,
}

impl BackfillGuard {
    /// Rows written so far, against the budget.
    fn spent(&self) -> u64 {
        self.direct.load(Ordering::Relaxed) + self.c.blob_rows() + self.c.tree_rows()
    }
}

#[async_trait::async_trait]
impl crate::repo::WriteGuard for BackfillGuard {
    async fn allowed(&self) -> bool {
        if (self.check)().is_err() {
            return false;
        }
        if self.spent() >= self.budget {
            self.over.store(true, Ordering::Relaxed);
            return false;
        }
        true
    }
}

/// A Bloom filter over blob hashes: no false negatives, so a blob it does
/// not hold is certainly not live.
struct Bloom {
    bits: Vec<u64>,
    mask: u64,
}

/// Probes per hash: about 1% false positives at 10 bits a blob.
const BLOOM_PROBES: u64 = 7;

impl Bloom {
    /// A filter for about `n` blobs, 10 bits each, rounded up to a power of
    /// two.
    fn with_capacity(n: usize) -> Bloom {
        let bits = (n.max(1 << 12) * 10).next_power_of_two();
        Bloom {
            bits: vec![0; bits / 64],
            mask: bits as u64 - 1,
        }
    }

    /// Bit indices of `h`: double hashing over two halves of the (already
    /// uniform) content hash.
    fn indices(&self, h: &Hash) -> impl Iterator<Item = u64> + '_ {
        let b = h.as_bytes();
        let h1 = u64::from_le_bytes(b[0..8].try_into().expect("8 bytes"));
        let h2 = u64::from_le_bytes(b[8..16].try_into().expect("8 bytes")) | 1;
        (0..BLOOM_PROBES).map(move |i| h1.wrapping_add(i.wrapping_mul(h2)) & self.mask)
    }

    fn insert(&mut self, h: &Hash) {
        let idx: Vec<u64> = self.indices(h).collect();
        for i in idx {
            self.bits[(i / 64) as usize] |= 1 << (i % 64);
        }
    }

    fn contains(&self, h: &Hash) -> bool {
        self.indices(h)
            .all(|i| self.bits[(i / 64) as usize] >> (i % 64) & 1 == 1)
    }
}

/// The live set: the blobs below the heads, and what was walked to find
/// them.
struct Live {
    /// The newest ref log entry read before the refs were last listed.
    seq: Option<u64>,
    heads: HashSet<ChangesetId>,
    trees: HashSet<Hash>,
    blobs: Bloom,
    added: usize,
}

/// New files of one level the live walk settles on the calling worker, by
/// a list of them (at most 2 MiB); past it, the list is dropped and the
/// map of files seen is scanned in a blocking task, a scan paid for by at
/// least this many new files. Small under test, to cross it.
#[cfg(not(test))]
const SORT_INLINE: usize = 1 << 16;
#[cfg(test)]
const SORT_INLINE: usize = 48;
#[cfg(test)]
pub(crate) const SORT_INLINE_FOR_TESTS: usize = SORT_INLINE;

/// A file the live walk has placed in a level already read.
const SETTLED: u64 = u64::MAX;

/// Where a level holds a file or subdirectory: the rank of the node in the
/// level's own order, then its place in the node. Lower is earlier.
fn place(rank: u32, at: usize) -> u64 {
    (u64::from(rank) << 32) | at as u64
}

/// Whether `order` names each of `0..n` once.
fn is_permutation(order: &[usize], n: usize) -> bool {
    if order.len() != n {
        return false;
    }
    let mut seen = vec![false; n];
    order
        .iter()
        .all(|&i| i < n && !std::mem::replace(&mut seen[i], true))
}

/// The new files of a level: listed while few, else to be found by a scan
/// of every file seen.
enum NewFiles {
    Listed(Vec<Hash>),
    Many,
}

/// The lists of the `n` nodes of a level just read: each node's files and
/// subdirectories first met in the level, in their places. Settles every
/// file of `seen` placed in the level and gives `seen` back, with how many
/// entries of it were visited.
fn settle(
    n: usize,
    mut seen: HashMap<Hash, u64>,
    dirs: HashMap<Hash, u64>,
    new: NewFiles,
) -> (Vec<WalkedNode>, HashMap<Hash, u64>, usize) {
    let mut files: Vec<Vec<(u32, Hash)>> = vec![Vec::new(); n];
    let mut visited = 0;
    let mut take = |h: &Hash, at: &mut u64| {
        files[(*at >> 32) as usize].push((*at as u32, *h));
        *at = SETTLED;
    };
    match new {
        NewFiles::Listed(list) => {
            for h in &list {
                visited += 1;
                take(h, seen.get_mut(h).expect("a listed file is seen"));
            }
        }
        NewFiles::Many => {
            for (h, at) in seen.iter_mut() {
                visited += 1;
                if *at != SETTLED {
                    take(h, at);
                }
            }
        }
    }
    let mut subdirs: Vec<Vec<(u32, Hash)>> = vec![Vec::new(); n];
    for (h, at) in dirs {
        subdirs[(at >> 32) as usize].push((at as u32, h));
    }
    let lists = files
        .into_iter()
        .zip(subdirs)
        .map(|(mut f, mut d)| {
            f.sort_unstable();
            d.sort_unstable();
            (
                f.into_iter().map(|(_, h)| h).collect(),
                d.into_iter().map(|(_, h)| h).collect(),
            )
        })
        .collect();
    (lists, seen, visited)
}

/// Number every key below `roots` from the nodes the walk found: depth
/// first, a directory, then its files, then its subdirectories, each key
/// once.
fn number_live(roots: Vec<Hash>, mut nodes: HashMap<Hash, WalkedNode>) -> HashMap<Hash, u32> {
    let total = nodes.values().map(|(files, _)| 1 + files.len()).sum();
    let mut order: HashMap<Hash, u32> = HashMap::with_capacity(total);
    let mut stack: Vec<Hash> = Vec::new();
    for root in roots {
        stack.push(root);
        while let Some(tree) = stack.pop() {
            if order.contains_key(&tree) {
                continue;
            }
            let at = order.len() as u32;
            order.insert(tree, at);
            let Some((files, dirs)) = nodes.remove(&tree) else {
                continue;
            };
            for f in files.iter() {
                let at = order.len() as u32;
                order.entry(*f).or_insert(at);
            }
            stack.extend(dirs.iter().rev().filter(|d| !order.contains_key(d)));
        }
    }
    order
}

/// A tree node as the live walk keeps it: the files and the subdirectories
/// first found in it.
type WalkedNode = (Box<[Hash]>, Box<[Hash]>);

/// What retention keeps live, as a derived segment pass of family
/// `content-v1` needs it (ADR 0106): every blob and tree node below a head
/// current now or within the window, each numbered once, so that a
/// directory's filter and its files' rows sit in the same blocks of a
/// segment: depth first, a directory, then its files, then its
/// subdirectories, counting a file or subdirectory that several nodes hold
/// only in the node where a walk of the heads' trees level by level finds it
/// first (a head's root comes at that head's turn). The numbers are a
/// locality key; nothing else depends on them.
#[derive(Debug)]
pub(crate) struct ContentLive {
    /// The newest ref log entry read before the refs were listed: a pass
    /// trusts this set only while it is still the newest.
    pub seq: Option<u64>,
    /// Retention is off: every row is kept, so every row is live (`order`
    /// still numbers the current heads' content).
    pub all: bool,
    order: Places,
}

/// Keys with a number each, 36 bytes a key and no room to grow: a table
/// that doubles holds 42 to 85. Sorted by key; keys are hashes, so their
/// leading bits, a slot for about four keys, say where to look. Made whole
/// at the end of a walk and never added to: what lands later waits for the
/// next walk.
#[derive(Debug, Default)]
struct Places {
    keys: Vec<(Hash, u32)>,
    /// `starts[p]`: the first key whose leading bits are `p` or more; one
    /// more entry than prefixes.
    starts: Vec<u32>,
    bits: u32,
}

impl Places {
    fn of(map: HashMap<Hash, u32>) -> Self {
        let mut keys: Vec<(Hash, u32)> = map.into_iter().collect();
        keys.sort_unstable();
        let bits = (keys.len() / 4).max(1).ilog2();
        let mut starts = vec![0u32; (1 << bits) + 1];
        for (k, _) in &keys {
            starts[Self::prefix(k, bits) + 1] += 1;
        }
        for i in 1..starts.len() {
            starts[i] += starts[i - 1];
        }
        Places { keys, starts, bits }
    }

    fn prefix(k: &Hash, bits: u32) -> usize {
        let b: [u8; 4] = k.as_bytes()[..4].try_into().expect("4 bytes");
        (u64::from(u32::from_be_bytes(b)) >> (32 - bits)) as usize
    }

    fn get(&self, k: &Hash) -> Option<u32> {
        if self.keys.is_empty() {
            return None;
        }
        let p = Self::prefix(k, self.bits);
        let part = &self.keys[self.starts[p] as usize..self.starts[p + 1] as usize];
        let i = part.binary_search_by(|(x, _)| x.cmp(k)).ok()?;
        Some(part[i].1)
    }

    fn memory(&self) -> usize {
        self.keys.capacity() * std::mem::size_of::<(Hash, u32)>() + self.starts.capacity() * 4
    }
}

#[cfg(test)]
impl ContentLive {
    /// A live set of just `keys`, in this order.
    pub(crate) fn of(keys: Vec<Hash>) -> Self {
        ContentLive {
            seq: None,
            all: false,
            order: Places::of(keys.into_iter().zip(0..).collect()),
        }
    }

    /// How many trees and files the pass found live.
    pub(crate) fn live_count(&self) -> usize {
        self.order.keys.len()
    }
}

impl ContentLive {
    /// Whether retention keeps `key`'s row.
    pub fn live(&self, key: &Hash) -> bool {
        self.all || self.order.get(key).is_some()
    }

    /// About the bytes it holds.
    pub fn memory(&self) -> usize {
        self.order.memory()
    }

    /// `key`'s place in the walk, if a head holds it.
    pub fn order(&self, key: &Hash) -> Option<u32> {
        self.order.get(key)
    }
}

impl Repo {
    /// [`ContentLive`] at `now` (Unix seconds): the heads of every ref, then
    /// with `keep` (retention on) every head the ref log names since `keep`
    /// (and `skew`) before `now`, newest first, as a retention pass finds
    /// them. Trees are read a level at a time, without filling the shared
    /// node cache or the blob store's caches, each distinct node once.
    pub(crate) async fn content_live(
        &self,
        keep: Option<Duration>,
        skew: Duration,
        now: i64,
    ) -> Result<ContentLive> {
        let walker = self.passing_caches();
        let seq = self.newest_seq().await?;
        let refs = self.meta().list_refs().await?;
        let mut heads: Vec<ChangesetId> = refs.values().copied().collect();
        if let Some(keep) = keep {
            let cutoff = now
                .saturating_sub(keep.as_secs().min(i64::MAX as u64) as i64)
                .saturating_sub(skew.as_secs().min(i64::MAX as u64) as i64);
            heads.extend(self.heads_since(cutoff).await?);
        }
        let mut seen = HashSet::new();
        heads.retain(|h| seen.insert(*h));
        walker.content_live_of(&heads, seq, keep.is_none()).await
    }

    /// How many keys [`Repo::content_live`] finds live, retention off: for
    /// tests in other crates of what the walk leaves in the caches.
    #[cfg(feature = "test-hooks")]
    pub async fn content_live_keys(&self) -> Result<usize> {
        Ok(self
            .content_live(None, Duration::ZERO, 0)
            .await?
            .order
            .keys
            .len())
    }

    /// [`Repo::content_live`] over the trees of `heads`.
    async fn content_live_of(
        &self,
        heads: &[ChangesetId],
        seq: Option<u64>,
        all: bool,
    ) -> Result<ContentLive> {
        let (owners, roots): (Vec<ChangesetId>, Vec<Hash>) =
            self.heads_and_roots(heads).await?.into_iter().unzip();
        let (nodes, _) = self.walk_first_found(&roots, &owners).await?;
        let order = number_live(roots, nodes);
        // A sort of up to millions of keys: off the async workers.
        let order = tokio::task::spawn_blocking(move || Places::of(order))
            .await
            .map_err(|e| Error::Other(format!("sorting the live content: {e}")))?;
        Ok(ContentLive { seq, all, order })
    }

    /// Every tree node below `roots` (each the tree of the head at the same
    /// place in `owners`), a level at a time.
    ///
    /// Each level is read in the order the store reads best
    /// ([`BlobStore::read_order`](leep_core::BlobStore::read_order)): in a
    /// repacked store the versions of a directory form one delta chain, and
    /// read together they decode it once, not once per version. What is
    /// found where is still decided by the level's own order, as a walk
    /// reading the level in that order finds it, so the numbers the walk
    /// gives stay those a search at the newest head was laid out for: a
    /// file or subdirectory first met in this level goes to the node
    /// earliest in the level that holds it, at its first place there, and
    /// only once the whole level is read.
    ///
    /// Beside the nodes, how many entries of the map of files seen settling
    /// the levels visited.
    async fn walk_first_found(
        &self,
        roots: &[Hash],
        owners: &[ChangesetId],
    ) -> Result<(HashMap<Hash, WalkedNode>, usize)> {
        let mut nodes: HashMap<Hash, WalkedNode> = HashMap::new();
        let mut visited = 0;
        let mut queued: HashMap<Hash, u32> = HashMap::new();
        // Every file found: [`SETTLED`] once its level is read, until then
        // the lowest place in this level holding it (see [`place`]). Kept
        // here, not beside it, so a level of a million new files holds
        // each hash once.
        let mut seen_files: HashMap<Hash, u64> = HashMap::new();
        let mut level: Vec<Hash> = Vec::new();
        for (i, r) in roots.iter().enumerate() {
            if let Entry::Vacant(e) = queued.entry(*r) {
                e.insert(i as u32);
                level.push(*r);
            }
        }
        while !level.is_empty() {
            let rank: HashMap<Hash, u32> = level
                .iter()
                .enumerate()
                .map(|(i, t)| (*t, i as u32))
                .collect();
            let order = self.blobs().read_order(&level).await?;
            let read_order: Vec<Hash> = if is_permutation(&order, level.len()) {
                order.into_iter().map(|i| level[i]).collect()
            } else {
                // A hint that would leave a node unread is not followed.
                tracing::warn!(
                    asked = level.len(),
                    answered = order.len(),
                    "the blob store's read order is not one of every node; reading in walk order"
                );
                level.clone()
            };
            // Subdirectories first met in this level, with the lowest place
            // holding each: far fewer than files.
            let mut first_dirs: HashMap<Hash, u64> = HashMap::new();
            let mut new_files = NewFiles::Listed(Vec::new());
            let mut lens = self.blobs().read_lens(&read_order).await?;
            if lens.len() != read_order.len() {
                // Only a hint: without it, reads stay at 64 nodes.
                tracing::warn!(
                    asked = read_order.len(),
                    answered = lens.len(),
                    "the blob store's lengths are not one for every node; reading as if unknown"
                );
                lens = vec![None; read_order.len()];
            }
            let mut reads = TreeReads::growing(&read_order, &lens);
            while let Some((chunk, read)) = self.read_batch(&mut reads, &queued, owners).await? {
                for (tree, node) in chunk.iter().zip(read) {
                    let r = rank[tree];
                    for (p, entry) in node.entries.values().enumerate() {
                        let at = place(r, p);
                        let slot = match *entry {
                            TreeEntry::Dir { tree } if !queued.contains_key(&tree) => {
                                first_dirs.entry(tree)
                            }
                            TreeEntry::Dir { .. } => continue,
                            TreeEntry::File { content, .. } => seen_files.entry(content),
                        };
                        match slot {
                            Entry::Vacant(e) => {
                                if let (TreeEntry::File { content, .. }, NewFiles::Listed(l)) =
                                    (entry, &mut new_files)
                                {
                                    if l.len() < SORT_INLINE {
                                        l.push(*content);
                                    } else {
                                        new_files = NewFiles::Many;
                                    }
                                }
                                e.insert(at);
                            }
                            // A file settled in an earlier level stays
                            // where that level put it.
                            Entry::Occupied(mut e) => {
                                let w = e.get_mut();
                                if *w != SETTLED {
                                    *w = (*w).min(at);
                                }
                            }
                        }
                    }
                }
            }
            let n = level.len();
            // Up to every key of a level: off the async workers when many.
            let many = matches!(new_files, NewFiles::Many) || first_dirs.len() > SORT_INLINE;
            let seen = std::mem::take(&mut seen_files);
            let (lists, seen, v) = if many {
                tokio::task::spawn_blocking(move || settle(n, seen, first_dirs, new_files))
                    .await
                    .map_err(|e| Error::Other(format!("sorting a level of the live walk: {e}")))?
            } else {
                settle(n, seen, first_dirs, new_files)
            };
            seen_files = seen;
            visited += v;
            let mut next = Vec::new();
            for (t, (files, dirs)) in level.iter().zip(lists) {
                let owner = queued[t];
                for d in dirs.iter() {
                    queued.insert(*d, owner);
                }
                next.extend_from_slice(&dirs);
                nodes.insert(*t, (files, dirs));
            }
            level = next;
        }
        Ok((nodes, visited))
    }

    /// [`walk_first_found`](Self::walk_first_found) reading each level in
    /// its own order, as the walk did before it read in the store's: the
    /// reference its numbers are checked against.
    #[cfg(test)]
    pub(crate) async fn walk_first_found_in_order(
        &self,
        roots: &[Hash],
        owners: &[ChangesetId],
    ) -> Result<HashMap<Hash, WalkedNode>> {
        // The files and subdirectories first found in each node: one under
        // many directories, or many versions of one, is kept once (the
        // order is a locality key, so where a shared one lands does not
        // matter). Every land makes new versions of the directories above
        // its files, so listing all a version holds would cost the window's
        // heads times how wide those directories are. Every list sized
        // exactly.
        let mut nodes: HashMap<Hash, WalkedNode> = HashMap::new();
        // Each queued node with the head whose tree reached it first (an
        // index into `owners`), whose tree holds it.
        let mut queued: HashMap<Hash, u32> = HashMap::new();
        let mut seen_files: HashSet<Hash> = HashSet::new();
        let mut level: Vec<Hash> = Vec::new();
        for (i, r) in roots.iter().enumerate() {
            if let Entry::Vacant(e) = queued.entry(*r) {
                e.insert(i as u32);
                level.push(*r);
            }
        }
        while !level.is_empty() {
            let mut next = Vec::new();
            // One node at a time, under the head that reached it: the
            // reference does not share the batching it checks.
            for tree in &level {
                let owner = queued[tree];
                let read = self.read_trees_shared(std::slice::from_ref(tree));
                let node = Repo::reading_under(&[owners[owner as usize]], read)
                    .await?
                    .pop()
                    .expect("one node read");
                let (mut files, mut dirs) = (Vec::new(), Vec::new());
                for entry in node.entries.values() {
                    match *entry {
                        TreeEntry::Dir { tree } => {
                            if let Entry::Vacant(e) = queued.entry(tree) {
                                e.insert(owner);
                                dirs.push(tree);
                            }
                        }
                        TreeEntry::File { content, .. } => {
                            if seen_files.insert(content) {
                                files.push(content);
                            }
                        }
                    }
                }
                next.extend_from_slice(&dirs);
                nodes.insert(*tree, (files.into_boxed_slice(), dirs.into_boxed_slice()));
            }
            level = next;
        }
        Ok(nodes)
    }

    /// The numbers the live walk of `heads` gives every key, read in the
    /// store's order, or with `in_order` in each level's own (the walk as it
    /// was, for reference).
    #[cfg(test)]
    pub(crate) async fn live_numbers(
        &self,
        heads: &[ChangesetId],
        in_order: bool,
    ) -> Result<HashMap<Hash, u32>> {
        let (owners, roots): (Vec<ChangesetId>, Vec<Hash>) =
            self.heads_and_roots(heads).await?.into_iter().unzip();
        let nodes = if in_order {
            self.walk_first_found_in_order(&roots, &owners).await?
        } else {
            self.walk_first_found(&roots, &owners).await?.0
        };
        Ok(number_live(roots, nodes))
    }

    /// [`Repo::live_numbers`] of the walk, and how many entries of its map
    /// of files seen settling the levels visited.
    #[cfg(test)]
    pub(crate) async fn live_numbers_visits(
        &self,
        heads: &[ChangesetId],
    ) -> Result<(HashMap<Hash, u32>, usize)> {
        let (owners, roots): (Vec<ChangesetId>, Vec<Hash>) =
            self.heads_and_roots(heads).await?.into_iter().unzip();
        let (nodes, visited) = self.walk_first_found(&roots, &owners).await?;
        Ok((number_live(roots, nodes), visited))
    }

    /// How many files and subdirectories the live walk of `heads` keeps
    /// listed at once.
    #[cfg(test)]
    pub(crate) async fn live_walk_listed(&self, heads: &[ChangesetId]) -> Result<usize> {
        let (owners, roots): (Vec<ChangesetId>, Vec<Hash>) =
            self.heads_and_roots(heads).await?.into_iter().unzip();
        let (nodes, _) = self.walk_first_found(&roots, &owners).await?;
        Ok(nodes.values().map(|(f, d)| f.len() + d.len()).sum())
    }

    /// The next nodes of `reads` and which they are, in order, read until
    /// they are [`BATCH`](super::tree_reads::BATCH) or hold
    /// [`BATCH_ENTRIES`](super::tree_reads::BATCH_ENTRIES) entries or, where
    /// the store knew their lengths,
    /// [`BATCH_BYTES`](super::tree_reads::BATCH_BYTES): never more than
    /// `BATCH` nodes, nor more than the entries or bytes and one read of
    /// [`TreeReads`]. `None` at the end.
    pub(super) async fn read_batch<'a>(
        &self,
        reads: &mut TreeReads<'a>,
        owner: &HashMap<Hash, u32>,
        owners: &[ChangesetId],
    ) -> Result<Option<(&'a [Hash], Vec<Arc<TreeNode>>)>> {
        let from = reads.rest();
        let (mut nodes, mut entries, mut bytes) = (Vec::new(), 0, 0);
        while let Some(trees) = reads.ask_in(nodes.len(), entries, bytes) {
            bytes = u64::saturating_add(bytes, reads.last_bytes());
            let read = self.read_owned(trees, owner, owners).await?;
            entries += reads.found(&read);
            nodes.extend(read);
        }
        Ok((!nodes.is_empty()).then(|| (&from[..nodes.len()], nodes)))
    }

    /// The nodes `chunk`, in order. The first read sets no changeset: an
    /// unstored node whose origin the caches still know is derived from
    /// that origin, as anywhere else, and only a node whose origin is lost
    /// misses. On a miss the chunk is read again in groups, each under the
    /// one head that reached its nodes first (`owner`), so a miss derives
    /// that head's tree only, never every head of the pass.
    ///
    /// Gives way first: nodes held in memory, by the blob cache above all,
    /// are read without waiting, and a walk that finds them all there would
    /// hold its worker, and with it perhaps the sockets, for seconds.
    async fn read_owned(
        &self,
        chunk: &[Hash],
        owner: &HashMap<Hash, u32>,
        owners: &[ChangesetId],
    ) -> Result<Vec<Arc<TreeNode>>> {
        tokio::task::yield_now().await;
        match Repo::under_no_changeset(self.read_trees_shared(chunk)).await {
            Err(Error::NotFound(_)) => {}
            read => return read,
        }
        let mut groups: BTreeMap<u32, Vec<Hash>> = BTreeMap::new();
        for t in chunk {
            groups.entry(owner[t]).or_default().push(*t);
        }
        let mut found: HashMap<Hash, Arc<TreeNode>> = HashMap::with_capacity(chunk.len());
        for (o, trees) in groups {
            let head = [owners[o as usize]];
            let read = Repo::reading_under(&head, Box::pin(self.read_trees_shared(&trees)));
            found.extend(trees.iter().copied().zip(read.await?));
        }
        Ok(chunk.iter().map(|t| found[t].clone()).collect())
    }

    /// The newest ref log entry's `seq` (`None` for an empty log): a
    /// [`ContentLive`] is current while this has not moved.
    pub(crate) async fn newest_ref_seq(&self) -> Result<Option<u64>> {
        self.newest_seq().await
    }

    /// One retention pass over the blob trigram rows (see the module docs),
    /// at `now` (Unix seconds). `check` is asked before every delete and
    /// every write (the backfill's rows, its filter derivations' batches,
    /// restores), and an error from it stops the pass: the server passes
    /// its lease check.
    pub async fn retire_search_rows(
        &self,
        opts: &RetentionOptions,
        now: i64,
        state: &mut RetentionState,
        check: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Result<RetentionReport> {
        let check: Check = Arc::new(check);
        let walker = self.without_node_caching();
        let mut report = RetentionReport::default();
        // Restores an earlier pass could not finish come first.
        if !state.pending.is_empty() {
            let pending = std::mem::take(&mut state.pending);
            let (done, left) = self.restore(&pending, &check).await;
            report.restored += done;
            if let Some((rest, e)) = left {
                state.pending = rest;
                return Err(e);
            }
        }
        let seq = self.newest_seq().await?;
        let mut quiet = seq == state.last_seq
            && state.last_deleted == 0
            && state.backfilled
            && state.last_full.is_some_and(|t| t.elapsed() < FORCE_EVERY)
            && !(opts.filters
                && self.filter_expiries.load(Ordering::Relaxed) != state.expiries_seen);
        // Filters removed with no ref moving (a `repair drop`, an expiry)
        // still wake a pass: the current roots' filter keys are asked, then
        // the filters present are read (64 at a time) to ask for the
        // keyframes their patches stand on. One root per distinct ref head,
        // a few KB each: small next to a backfill.
        if quiet && opts.filters {
            let refs = self.meta().list_refs().await?;
            quiet = walker.missing_root_filters(&refs).await?.is_empty();
        }
        if quiet {
            report.skipped = true;
            return Ok(report);
        }
        let refs = self.meta().list_refs().await?;
        let done = walker.backfill(&refs, opts, state, &check).await?;
        report.backfilled = done.rows;
        report.filters = done.filters;
        report.backfill_failed = done.failed;

        let cutoff = now
            .saturating_sub(opts.keep.as_secs().min(i64::MAX as u64) as i64)
            .saturating_sub(opts.skew.as_secs().min(i64::MAX as u64) as i64);
        let rows = self.meta().estimate_derived(BLOB_KIND).await?.rows
            + self.meta().estimate_derived(RETIRED_BLOB_KIND).await?.rows;
        let mut live = Live {
            seq,
            heads: HashSet::new(),
            trees: HashSet::new(),
            blobs: Bloom::with_capacity((rows as usize).saturating_mul(2)),
            added: 0,
        };
        let mut heads: Vec<ChangesetId> = refs.values().copied().collect();
        heads.extend(self.heads_since(cutoff).await?);
        walker.add_heads(&mut live, heads).await?;
        let batch = opts.batch.max(1);
        for kind in [BLOB_KIND, RETIRED_BLOB_KIND] {
            let mut after = None;
            loop {
                let started = Instant::now();
                let keys = self.meta().list_derived_keys(kind, after, batch).await?;
                let Some(&last) = keys.last() else {
                    break;
                };
                after = Some(last);
                report.examined += keys.len() as u64;
                let mut doomed: Vec<Hash> = keys
                    .into_iter()
                    .filter(|k| !live.blobs.contains(k))
                    .collect();
                if doomed.is_empty() {
                    continue;
                }
                // Heads that appeared since the walk join the live set
                // before anything is deleted.
                walker.add_moved_refs(&mut live).await?;
                doomed.retain(|k| !live.blobs.contains(k));
                if doomed.is_empty() {
                    continue;
                }
                check()?;
                let n = self.meta().delete_derived_keys(&[kind], &doomed).await?;
                report.deleted += n;
                metrics::counter!("leep_search_retention_rows_total", "kind" => kind, "outcome" => "deleted")
                    .increment(n);
                // A head that appeared between that check and the delete
                // may hold a blob whose row is gone: derive it again now.
                let fresh = walker.add_moved_refs(&mut live).await?;
                let back: Vec<Hash> = doomed
                    .iter()
                    .filter(|k| fresh.contains(*k))
                    .copied()
                    .collect();
                if !back.is_empty() {
                    let (done, left) = self.restore(&back, &check).await;
                    report.restored += done;
                    if let Some((rest, e)) = left {
                        state.pending = rest;
                        return Err(e);
                    }
                }
                let rest = started.elapsed() * opts.rest_factor;
                if !rest.is_zero() {
                    tokio::time::sleep(rest.min(Duration::from_secs(10))).await;
                }
            }
        }
        if let Some(every) = opts.expire_filters {
            let at = *state.filters_at.get_or_insert_with(Instant::now);
            if at.elapsed() >= every {
                report.filters_expired = walker.expire_filter_rows(&mut live, opts, &check).await?;
                state.filters_at = Some(Instant::now());
            }
        }
        state.last_seq = seq;
        state.last_deleted = report.deleted + report.filters_expired;
        state.last_full = Some(Instant::now());
        report.heads = live.heads.len();
        report.trees = live.trees.len();
        report.live_blobs = live.added;
        metrics::gauge!("leep_search_retention_live_blobs").set(live.added as f64);
        Ok(report)
    }

    /// Delete the rows of the directory filters no head in the window
    /// holds, root first (ADR 0109, [`super::filter_expiry`]), where no
    /// derived segment pass does: their tree nodes' parent edges order the
    /// deletes, parents first, so a stored filter still means its whole
    /// subtree is stored after each one. A filter a segment holds (one
    /// written before segments were turned off) is kept, with its subtree.
    /// Heads that appeared join the live set before each delete; one that
    /// appears after has what it lacks derived by the backfill, which a
    /// removal makes check every node again.
    async fn expire_filter_rows(
        &self,
        live: &mut Live,
        opts: &RetentionOptions,
        check: &Check,
    ) -> Result<u64> {
        let batch = opts.batch.max(1);
        let mut held: HashMap<Hash, Held> = HashMap::new();
        let mut after = None;
        loop {
            let keys = self
                .row_meta()
                .list_derived_keys(TREE_KIND, after, 10_000)
                .await?;
            let Some(&last) = keys.last() else {
                break;
            };
            after = Some(last);
            for k in keys.into_iter().filter(|k| !live.trees.contains(k)) {
                held.entry(k).or_default().row = true;
            }
        }
        self.segments().refresh(&**self.row_meta()).await?;
        for k in self
            .segments()
            .family(crate::derived_segments::codec::FAMILY_CONTENT)
            .keys_with(crate::derived_segments::codec::COL_TREE_TRIGRAMS)
        {
            if !live.trees.contains(&k) {
                let h = held.entry(k).or_default();
                h.seg = true;
                h.pinned = true;
            }
        }
        if held.is_empty() {
            return Ok(0);
        }
        let dead: HashSet<Hash> = held.keys().copied().collect();
        let kids = filter_expiry::children(self, &dead).await?;
        drop(dead);
        let plan = filter_expiry::plan(&held, &kids, true);
        let mut deleted = 0;
        for level in &plan.rows {
            for chunk in level.chunks(batch) {
                // Heads that appeared since the walk join the live set
                // before anything is deleted: their subtrees are live.
                self.add_moved_refs(live).await?;
                let doomed: Vec<Hash> = chunk
                    .iter()
                    .filter(|k| !live.trees.contains(*k))
                    .copied()
                    .collect();
                if doomed.is_empty() {
                    continue;
                }
                check()?;
                deleted += self
                    .meta()
                    .delete_derived_keys(&[TREE_KIND], &doomed)
                    .await?;
                for k in &doomed {
                    self.search_trees.remove(k);
                }
            }
        }
        if deleted > 0 {
            self.filter_expiries.fetch_add(1, Ordering::Relaxed);
            metrics::counter!("leep_search_retention_rows_total", "kind" => TREE_KIND, "outcome" => "expired")
                .increment(deleted);
        }
        Ok(deleted)
    }

    /// The newest ref log entry's `seq`, `None` for an empty log.
    async fn newest_seq(&self) -> Result<Option<u64>> {
        Ok(self
            .meta()
            .ref_log(None, None, 1)
            .await?
            .first()
            .map(|e| e.seq))
    }

    /// Derive the whole rows of deleted `blobs` again, each tried
    /// [`RESTORE_TRIES`] times, each write after asking `check` (the
    /// pass's lease). Returns how many were stored and, if one could not
    /// be or the lease was lost, those left (it included) with the error.
    async fn restore(&self, blobs: &[Hash], check: &Check) -> (u64, Option<(Vec<Hash>, Error)>) {
        let mut done = 0;
        for (i, blob) in blobs.iter().enumerate() {
            if let Err(e) = check() {
                return (done, Some((blobs[i..].to_vec(), e)));
            }
            let mut last = None;
            for _ in 0..RESTORE_TRIES {
                match self.restore_one(*blob).await {
                    Ok(()) => {
                        last = None;
                        break;
                    }
                    Err(e) => last = Some(e),
                }
            }
            if let Some(e) = last {
                return (done, Some((blobs[i..].to_vec(), e)));
            }
            done += 1;
            metrics::counter!("leep_search_retention_rows_total", "kind" => BLOB_KIND, "outcome" => "restored")
                .increment(1);
        }
        (done, None)
    }

    /// The whole row of `blob`, computed from its bytes and stored unless a
    /// row is there by now. A blob no longer stored (collected) needs none.
    async fn restore_one(&self, blob: Hash) -> Result<()> {
        let Some(data) = self.read_content(&blob).await? else {
            return Ok(());
        };
        let row = bytes::Bytes::from(BlobRow::of(&data).encode());
        self.meta()
            .put_derived_if_absent(BLOB_KIND, &blob, row)
            .await?;
        Ok(())
    }

    /// Every head a ref held at some time since `cutoff`: the old and new
    /// heads of the ref log's moves since then, newest first. Entries are
    /// stamped by the clock of the server that applied them, so `cutoff`
    /// already includes the allowance for skew.
    async fn heads_since(&self, cutoff: i64) -> Result<Vec<ChangesetId>> {
        let mut out = Vec::new();
        let mut before = None;
        loop {
            let page = self.meta().ref_log(None, before, REF_LOG_PAGE).await?;
            let full = page.len() == REF_LOG_PAGE;
            let mut past = false;
            for e in page {
                before = Some(e.seq);
                if e.time < cutoff {
                    past = true;
                    break;
                }
                out.extend(e.old);
                out.extend(e.new);
            }
            if past || !full {
                return Ok(out);
            }
        }
    }

    /// If the ref log moved since the refs were last listed, list them
    /// again and add the blobs of heads not yet live; returns the blobs
    /// found below trees not walked before (exactly, not through the
    /// filter). The newest `seq` is read before the refs, so a move after
    /// the read shows in the listing or in a later `seq`.
    async fn add_moved_refs(&self, live: &mut Live) -> Result<HashSet<Hash>> {
        let seq = self.newest_seq().await?;
        if seq == live.seq {
            return Ok(HashSet::new());
        }
        live.seq = seq;
        let refs = self.meta().list_refs().await?;
        let new: Vec<ChangesetId> = refs
            .values()
            .filter(|h| !live.heads.contains(h))
            .copied()
            .collect();
        self.add_heads(live, new).await
    }

    /// The root trees of `ids`, each beside its changeset, those whose
    /// changeset is gone (collected, holding nothing a search can reach)
    /// left out.
    async fn heads_and_roots(&self, ids: &[ChangesetId]) -> Result<Vec<(ChangesetId, Hash)>> {
        let mut out = Vec::new();
        for chunk in ids.chunks(KEY_BATCH) {
            match self.root_trees(chunk).await {
                Ok(roots) => out.extend(chunk.iter().copied().zip(roots)),
                Err(_) => {
                    for id in chunk {
                        match self.root_tree(*id).await {
                            Ok(t) => out.push((*id, t)),
                            Err(Error::NotFound(_)) => {}
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// Walk the trees of `heads` not walked yet, iteratively, and add their
    /// blobs to `live`; returns the blobs found below trees not walked
    /// before.
    async fn add_heads(&self, live: &mut Live, heads: Vec<ChangesetId>) -> Result<HashSet<Hash>> {
        let todo: Vec<ChangesetId> = heads
            .into_iter()
            .filter(|h| live.heads.insert(*h))
            .collect();
        // Each node walked, by the head that reached it first: a node the
        // caches lost is derived from that head's tree alone
        // ([`Repo::read_owned`]).
        let pairs = self.heads_and_roots(&todo).await?;
        let owners: Vec<ChangesetId> = pairs.iter().map(|(h, _)| *h).collect();
        let mut owner: HashMap<Hash, u32> = HashMap::new();
        let mut level: Vec<Hash> = Vec::new();
        for (i, (_, t)) in pairs.iter().enumerate() {
            if live.trees.insert(*t) {
                owner.insert(*t, i as u32);
                level.push(*t);
            }
        }
        let mut added = HashSet::new();
        while !level.is_empty() {
            let mut next = Vec::new();
            let mut reads = TreeReads::new(&level);
            while let Some((chunk, read)) = self.read_batch(&mut reads, &owner, &owners).await? {
                for (at, node) in chunk.iter().zip(read) {
                    let o = owner[at];
                    for entry in node.entries.values() {
                        match *entry {
                            TreeEntry::Dir { tree } => {
                                if live.trees.insert(tree) {
                                    owner.insert(tree, o);
                                    next.push(tree);
                                }
                            }
                            TreeEntry::File { content, .. } => {
                                live.blobs.insert(&content);
                                live.added += 1;
                                added.insert(content);
                            }
                        }
                    }
                }
            }
            level = next;
        }
        Ok(added)
    }

    /// Derive the missing rows of the current heads' blobs and, with
    /// `opts.filters`, their missing directory filters, walking only the
    /// tree nodes not checked before. Every row written, by either, counts
    /// against `opts.backfill_rows`; past it the pass leaves the rest to the
    /// next pass. A node is remembered once every searchable file below it
    /// has a row (and, with `opts.filters`, its filter is stored); a current
    /// root is asked about its filter every pass, remembered or not, and the
    /// memory is cleared every [`FORCE_EVERY`], so filters or rows removed
    /// since (an expiry, a `repair drop`) are found again. A row or filter
    /// that cannot be derived is counted, warned about once, and left to the
    /// next pass; a lost lease (`check`) stops the pass, and every write
    /// asks it first.
    async fn backfill(
        &self,
        refs: &BTreeMap<String, ChangesetId>,
        opts: &RetentionOptions,
        state: &mut RetentionState,
        check: &Check,
    ) -> Result<Backfill> {
        let stale = state
            .verified_since
            .is_none_or(|t| t.elapsed() >= FORCE_EVERY);
        // Filters removed at rest since (ADR 0109): every node is checked
        // again, as a concurrent derivation may have stored a parent over
        // one. Counted in this process only; another server's removals are
        // found within FORCE_EVERY.
        let expiries = self.filter_expiries.load(Ordering::Relaxed);
        let expired = opts.filters && expiries != state.expiries_seen;
        state.expiries_seen = expiries;
        if state.verified.len() > VERIFIED_CAP || stale || expired {
            state.verified.clear();
            state.verified_since = Some(Instant::now());
        }
        let heads: Vec<ChangesetId> = refs
            .values()
            .copied()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let pairs = self.heads_and_roots(&heads).await?;
        // Every current root's filter, asked every pass (keys, then the
        // patches' keyframes): a root remembered as checked whose filter is
        // gone since, or stands on a keyframe that is, is checked again.
        let missing_roots = if opts.filters {
            self.roots_without_filters(pairs.iter().map(|(_, r)| *r))
                .await?
        } else {
            HashSet::new()
        };
        for root in &missing_roots {
            state.verified.remove(root);
        }
        let mut seen: HashSet<Hash> = HashSet::new();
        // The head of each root, for its predecessor.
        let mut head_of: HashMap<Hash, ChangesetId> = HashMap::new();
        // Each node walked, by the head that reached it first: a node the
        // caches lost is derived from that head's tree alone, never from
        // every head's ([`Repo::read_owned`]).
        let owners: Vec<ChangesetId> = pairs.iter().map(|(h, _)| *h).collect();
        let mut owner: HashMap<Hash, u32> = HashMap::new();
        let mut level: Vec<Hash> = Vec::new();
        for (i, (head, root)) in pairs.into_iter().enumerate() {
            if !state.verified.contains(&root) && seen.insert(root) {
                head_of.insert(root, head);
                owner.insert(root, i as u32);
                level.push(root);
            }
        }
        // Nodes whose filter is read to see that it resolves: the roots
        // (answered above), then the children of a node whose derivation
        // failed. A stored filter means its whole subtree is stored, but a
        // derivation racing an expiry at rest (ADR 0109) can store a parent
        // over a child removed a moment later, so every other node walked
        // is asked too, for keys only.
        let mut ask: HashSet<Hash> = HashSet::new();
        // Filter derivations write through a guard that asks the lease and
        // the budget before each flush.
        let guard = Arc::new(BackfillGuard {
            check: check.clone(),
            c: Arc::new(Counters::default()),
            direct: AtomicU64::new(0),
            budget: opts.backfill_rows as u64,
            over: AtomicBool::new(false),
        });
        let deriver = self.with_write_guard(guard.clone());
        let c = &*guard.c;
        // Nodes whose filter derivation failed, and those left for the next
        // pass because the budget ran out (not walked below).
        let mut unfiltered: HashSet<Hash> = HashSet::new();
        let mut deferred: HashSet<Hash> = HashSet::new();
        let mut failed = Failures::default();
        let mut complete = true;
        // Per level, each node walked: whether its own files all have rows
        // (and its filter is stored), and its subdirectories. A node is
        // remembered only once its whole subtree is, so the levels are
        // judged bottom up afterwards.
        let mut walked: Vec<Vec<(Hash, bool, Vec<Hash>)>> = Vec::new();
        while !level.is_empty() {
            let mut this_level = Vec::new();
            let mut next = Vec::new();
            let mut reads = TreeReads::new(&level);
            while let Some((chunk, nodes)) = self.read_batch(&mut reads, &owner, &owners).await? {
                let mut lacking: Vec<Hash> = chunk
                    .iter()
                    .filter(|t| missing_roots.contains(t))
                    .copied()
                    .collect();
                let want: Vec<Hash> = chunk
                    .iter()
                    .filter(|t| ask.contains(t) && !missing_roots.contains(t))
                    .copied()
                    .collect();
                if !want.is_empty() {
                    let have = self.filters_resolve(&want).await?;
                    lacking.extend(
                        want.into_iter()
                            .zip(have)
                            .filter(|(_, h)| !h)
                            .map(|(t, _)| t),
                    );
                }
                if opts.filters {
                    let keys: Vec<Hash> = chunk
                        .iter()
                        .filter(|t| {
                            !ask.contains(t)
                                && !missing_roots.contains(t)
                                && !head_of.contains_key(t)
                        })
                        .copied()
                        .collect();
                    if !keys.is_empty() {
                        let have = self.meta().derived_present(TREE_KIND, &keys).await?;
                        lacking.extend(
                            keys.into_iter()
                                .zip(have)
                                .filter(|(_, h)| !h)
                                .map(|(t, _)| t),
                        );
                    }
                }
                for tree in lacking {
                    check()?;
                    if guard.spent() >= guard.budget {
                        deferred.insert(tree);
                        complete = false;
                        continue;
                    }
                    // Under the head that reached the node (ADR 0069).
                    let by = [owners[owner[&tree] as usize]];
                    let derive = deriver.derive_filter(tree, head_of.get(&tree), c);
                    if let Err(e) = Repo::under(&by, derive).await {
                        // A lost lease stops the pass rather than failing
                        // every directory below.
                        check()?;
                        if guard.over.load(Ordering::Relaxed) {
                            deferred.insert(tree);
                        } else {
                            failed.add(TREE_KIND, &e);
                            unfiltered.insert(tree);
                        }
                        complete = false;
                    }
                }
                let mut files: Vec<(Hash, u64)> = Vec::new();
                for (tree, node) in chunk.iter().zip(&nodes) {
                    if deferred.contains(tree) {
                        continue;
                    }
                    let lost = unfiltered.contains(tree);
                    let o = owner[tree];
                    for entry in node.entries.values() {
                        match *entry {
                            TreeEntry::Dir { tree } => {
                                // Below a filter that could not be derived,
                                // a child checked before may have lost its
                                // filter too: asked again.
                                if lost {
                                    state.verified.remove(&tree);
                                }
                                if !state.verified.contains(&tree) && seen.insert(tree) {
                                    owner.insert(tree, o);
                                    next.push(tree);
                                    if lost {
                                        ask.insert(tree);
                                    }
                                }
                            }
                            TreeEntry::File {
                                content,
                                kind,
                                size,
                            } if kind != FileKind::Symlink => files.push((content, size)),
                            TreeEntry::File { .. } => {}
                        }
                    }
                }
                files.sort_unstable();
                files.dedup();
                let mut short: HashSet<Hash> = HashSet::new();
                for (blob, size) in self.blobs_without_rows(&files).await? {
                    if guard.spent() >= guard.budget {
                        short.insert(blob);
                        complete = false;
                        continue;
                    }
                    let row = match self.fresh_blob_row(blob, size, c).await {
                        Ok(row) => row,
                        Err(e) => {
                            failed.add(BLOB_KIND, &e);
                            short.insert(blob);
                            complete = false;
                            continue;
                        }
                    };
                    // Every write of the pass asks its lease, these too.
                    check()?;
                    self.meta()
                        .put_derived_if_absent(BLOB_KIND, &blob, bytes::Bytes::from(row.encode()))
                        .await?;
                    guard.direct.fetch_add(1, Ordering::Relaxed);
                }
                for (tree, node) in chunk.iter().zip(&nodes) {
                    let own = !unfiltered.contains(tree)
                        && !deferred.contains(tree)
                        && node.entries.values().all(|e| match e {
                            TreeEntry::File { content, .. } => !short.contains(content),
                            TreeEntry::Dir { .. } => true,
                        });
                    let dirs = node
                        .entries
                        .values()
                        .filter_map(|e| match e {
                            TreeEntry::Dir { tree } => Some(*tree),
                            TreeEntry::File { .. } => None,
                        })
                        .collect();
                    this_level.push((*tree, own, dirs));
                }
            }
            walked.push(this_level);
            level = next;
        }
        for nodes in walked.into_iter().rev() {
            for (tree, own, dirs) in nodes {
                if own && dirs.iter().all(|d| state.verified.contains(d)) {
                    state.verified.insert(tree);
                }
            }
        }
        state.backfilled = complete;
        // Rows the filter derivations computed count as backfilled too.
        let rows = guard.direct.load(Ordering::Relaxed) + c.blob_rows();
        let filters = c.tree_rows();
        if rows > 0 {
            metrics::counter!("leep_search_retention_rows_total", "kind" => BLOB_KIND, "outcome" => "backfilled")
                .increment(rows);
        }
        if filters > 0 {
            metrics::counter!("leep_search_retention_rows_total", "kind" => TREE_KIND, "outcome" => "backfilled")
                .increment(filters);
        }
        for (kind, n) in [(BLOB_KIND, failed.rows), (TREE_KIND, failed.filters)] {
            if n > 0 {
                metrics::counter!("leep_search_retention_rows_total", "kind" => kind, "outcome" => "failed")
                    .increment(n);
            }
        }
        if let Some(first) = &failed.first {
            tracing::warn!(
                failed = failed.n,
                error = %first,
                "search retention's backfill could not derive some rows or directory filters of current heads; the next pass tries again"
            );
        }
        Ok(Backfill {
            rows,
            filters,
            failed: failed.n,
        })
    }

    /// The current heads' roots whose directory filter does not resolve
    /// ([`Repo::filters_resolve`]).
    async fn missing_root_filters(
        &self,
        refs: &BTreeMap<String, ChangesetId>,
    ) -> Result<HashSet<Hash>> {
        let heads: Vec<ChangesetId> = refs
            .values()
            .copied()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let pairs = self.heads_and_roots(&heads).await?;
        self.roots_without_filters(pairs.into_iter().map(|(_, r)| r))
            .await
    }

    /// Those of `roots` whose directory filter is not stored.
    async fn roots_without_filters(
        &self,
        roots: impl Iterator<Item = Hash>,
    ) -> Result<HashSet<Hash>> {
        let roots: Vec<Hash> = roots.collect::<HashSet<_>>().into_iter().collect();
        let mut missing = HashSet::new();
        for chunk in roots.chunks(KEY_BATCH) {
            let have = self.filters_resolve(chunk).await?;
            missing.extend(chunk.iter().zip(have).filter(|(_, h)| !h).map(|(r, _)| *r));
        }
        Ok(missing)
    }

    /// Whether each of `trees` has a filter a search can read: stored (a
    /// row, or a value in a live segment) and whole, or a patch whose
    /// keyframe is stored. A patch on a keyframe that is gone counts as
    /// missing (ADR 0109: keyframes expire), as it does for a search, and
    /// what this process cached of it is forgotten, so the derivation that
    /// follows reads the store instead of the cache. Keys are asked first;
    /// only the filters present are read, a few at a time.
    async fn filters_resolve(&self, trees: &[Hash]) -> Result<Vec<bool>> {
        let mut have = self.meta().derived_present(TREE_KIND, trees).await?;
        let present: Vec<usize> = (0..trees.len()).filter(|&i| have[i]).collect();
        for chunk in present.chunks(FILTER_READS) {
            let keys: Vec<Hash> = chunk.iter().map(|&i| trees[i]).collect();
            let rows = self.meta().get_derived_many(TREE_KIND, &keys).await?;
            let mut on: Vec<(usize, Hash)> = Vec::new();
            for (&i, row) in chunk.iter().zip(rows) {
                match row.as_deref().map(TreeRow::parse) {
                    Some(Ok(TreeRow::Patch(p))) => on.push((i, p.base)),
                    Some(_) => {}
                    // Gone since the keys were asked.
                    None => have[i] = false,
                }
            }
            if on.is_empty() {
                continue;
            }
            let bases: Vec<Hash> = on.iter().map(|(_, b)| *b).collect();
            let stored = self.meta().derived_present(KEYFRAME_KIND, &bases).await?;
            for ((i, base), ok) in on.into_iter().zip(stored) {
                if !ok {
                    have[i] = false;
                    self.search_trees.remove(&trees[i]);
                    self.search_trees.remove(&keyframe_cache_key(&base));
                }
            }
        }
        Ok(have)
    }

    /// Derive the missing filter of the tree node `tree` as the warmer
    /// does, with its subtree's missing filters and rows: patched after
    /// the first parent's tree when `head` is the changeset it is the root
    /// of.
    async fn derive_filter(
        &self,
        tree: Hash,
        head: Option<&ChangesetId>,
        c: &Counters,
    ) -> Result<()> {
        let Some(&id) = head else {
            self.tree_row_after(tree, None, c).await?;
            return Ok(());
        };
        // The parent is read once, for both the scope and the predecessor,
        // and the predecessor's root is read inside the scope.
        let parent = self.search_parent(id).await?;
        let derive = async {
            let pred = self.search_pred(parent).await?;
            self.tree_row_after(tree, pred, c).await
        };
        Repo::reading_under(&super::index::pred_scope(id, parent), Box::pin(derive)).await?;
        Ok(())
    }

    /// Those of `files` with neither a `blob-trigrams-v2` nor a
    /// `blob-trigrams-v1` row, asked for keys only.
    async fn blobs_without_rows(&self, files: &[(Hash, u64)]) -> Result<Vec<(Hash, u64)>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<Hash> = files.iter().map(|f| f.0).collect();
        let v2 = self.meta().derived_present(BLOB_KIND, &keys).await?;
        let lacking: Vec<(Hash, u64)> = files
            .iter()
            .zip(v2)
            .filter(|(_, p)| !p)
            .map(|(f, _)| *f)
            .collect();
        if lacking.is_empty() {
            return Ok(lacking);
        }
        let keys: Vec<Hash> = lacking.iter().map(|f| f.0).collect();
        let v1 = self
            .meta()
            .derived_present(RETIRED_BLOB_KIND, &keys)
            .await?;
        Ok(lacking
            .into_iter()
            .zip(v1)
            .filter(|(_, p)| !p)
            .map(|(f, _)| f)
            .collect())
    }
}

#[cfg(test)]
mod places_tests {
    use super::*;

    /// A live set's sorted keys answer as the map they came from: every key
    /// its number, no other key one, also when many share leading bits.
    #[test]
    fn places_answer_as_the_map_they_came_from() {
        let hash = |i: u32| Hash::of_blob(&i.to_le_bytes());
        let alike = |i: u32| -> Hash {
            let hex = format!("{}{i:08x}", "07".repeat(28));
            hex.parse().unwrap()
        };
        for n in [0u32, 1, 3, 4, 9, 1000, 20_000] {
            let map: HashMap<Hash, u32> = (0..n)
                .map(|i| (hash(i), i))
                .chain((0..n / 10).map(|i| (alike(i), n + i)))
                .collect();
            let places = Places::of(map.clone());
            assert_eq!(places.keys.len(), map.len());
            for (k, at) in &map {
                assert_eq!(places.get(k), Some(*at));
            }
            for i in n..n + 500 {
                assert_eq!(places.get(&hash(i)), None);
                assert_eq!(places.get(&alike(i)), None);
            }
            assert!(places.memory() <= map.len() * 40 + 256, "{n}");
        }
    }
}

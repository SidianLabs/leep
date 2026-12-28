//! Blob garbage collection.
//!
//! Changesets are never deleted, so everything they reference is live: every
//! `Modify` content hash, plus every tree node and file blob reachable from
//! each changeset's root tree. Any other blob is garbage, provided it is older
//! than a grace window that protects uploads whose changeset is not stored
//! yet. Deleting is two-phase and fenced (ADR 0012): [`condemn`] marks
//! candidates in meta, [`collect`] deletes the ones still condemned after a
//! fence, so no delete races a request that might reference the blob.
//!
//! The mark set holds one 32-byte hash per live blob and tree node, so memory
//! grows linearly with the number of distinct live blobs (roughly 50 bytes
//! each). Subtrees shared between snapshots are walked once. Each mark
//! records what it walked, so the next one walks only what is new (ADR
//! 0033), as sorted segments in the blob store ([`crate::gc_segments`], ADR
//! 0103); stores marked before that keep [`GC_MARK`] rows, which count until
//! they are retired.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::future::{join_all, try_join_all};
use leep_core::{
    Changeset, ChangesetId, DerivedRow, Error, FileChange, Hash, Result, TreeEntry, TreeNode,
};

use crate::gc_segments::MarkRecord;
use crate::Repo;

/// Page size for changeset and blob listings.
const PAGE: usize = 1000;

/// Blob writes in flight in [`Repo::put_rescuing_many_loose`]. Each is
/// independent and content addressed, so order does not matter, and a store
/// that syncs every write gets them done together.
const LOOSE_WRITES_IN_FLIGHT: usize = 4;

/// Fence reads in flight in [`Repo::missing_blobs`], for the hashes that
/// have a condemnation row (or all of them, if the batched read failed).
const FENCES_IN_FLIGHT: usize = 64;

/// Hashes per batched condemnation read in [`Repo::missing_blobs`], and how
/// many such reads run at once: a 90,000-key lookup is one index probe per
/// key in one backend, so splitting it lets several backends share it.
const CONDEMNED_READ_CHUNK: usize = 8192;
const CONDEMNED_READS_IN_FLIGHT: usize = 4;

/// Derived-data kind recording when a client was last told a blob already
/// exists, or uploaded it (value: unix seconds, big-endian). A client that
/// hears "present" skips the upload and references the blob in a changeset it
/// creates later, so the blob's own modification time says nothing about that
/// use. GC keeps claimed blobs for the grace window like freshly uploaded
/// ones.
pub const BLOB_CLAIM: &str = "blob-claim-v1";

/// Derived-data kind marking a blob GC has condemned (value: unix seconds,
/// big-endian, from the GC host's clock). A condemned blob is reported missing
/// and rejected in changesets until it is uploaded again.
pub const BLOB_CONDEMNED: &str = "blob-condemned-v1";

/// Derived-data kind recording that a condemnation was answered by an upload
/// (value: the condemnation time it answers, big-endian). A blob is condemned
/// iff its condemnation time is strictly greater than this. The value is the
/// observed condemnation time, not the server's clock, so racing writers store
/// the same bytes and server clock skew cannot undo a rescue.
pub const BLOB_RESCUE: &str = "blob-rescue-v1";

/// Derived-data kind for the delete handshake (value: condemnation time,
/// big-endian, then one state byte). Collect sets it before its final rescue
/// check and uploads read it after writing their rescue, so one of the two
/// always sees the other. `deleted` tells a waiting upload to store its bytes
/// again, not that the blob is gone: a dead run's delete of a rescued blob is
/// settled as `deleted` whether or not it took the bytes.
pub const BLOB_DOOM: &str = "blob-doom-v1";

/// Derived-data kind recording when a collect first saw a blob's doom say
/// `deleted` (value: the condemnation time that doom answers, then the
/// collect's start time, both 8-byte big-endian). Fence rows are pruned
/// only [`FENCE_ROW_RETENTION`] after it, so their age counts from that
/// doom, not the condemnation (ADR 0012). Read by no request path; an
/// older binary ignores it.
pub const BLOB_DOOM_SEEN: &str = "blob-doom-seen-v1";

/// How long an upload waits for an in-progress delete of the same blob before
/// giving up with a retryable conflict.
pub(crate) const DOOM_WAIT: Duration = Duration::from_secs(30);
pub(crate) const DOOM_POLL: Duration = Duration::from_millis(25);

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Time source for GC, so tests can run a fence without waiting.
#[async_trait]
pub trait Clock: Send + Sync {
    /// Unix seconds.
    fn now(&self) -> i64;
    async fn sleep(&self, d: Duration);
}

pub struct SystemClock;

#[async_trait]
impl Clock for SystemClock {
    fn now(&self) -> i64 {
        unix_now()
    }

    async fn sleep(&self, d: Duration) {
        tokio::time::sleep(d).await;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Doom {
    Deleting = 0,
    Abandoned = 1,
    Deleted = 2,
}

/// What meta says about one blob's condemnation, read in the order the
/// protocol needs: condemnation, rescue, then doom.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BlobFence {
    condemned: Option<i64>,
    rescued: Option<i64>,
    doom: Option<(i64, Doom)>,
}

impl BlobFence {
    fn is_condemned(&self) -> bool {
        match self.condemned {
            Some(c) => self.rescued.is_none_or(|r| c > r),
            None => false,
        }
    }

    fn doom_state(&self) -> Option<Doom> {
        match (self.condemned, self.doom) {
            (Some(c), Some((e, d))) if e == c => Some(d),
            _ => None,
        }
    }

    /// Callers must not rely on the stored copy: it is condemned, or a delete
    /// of it may be in flight.
    fn blocked(&self) -> bool {
        self.is_condemned() || self.doom_state() == Some(Doom::Deleting)
    }
}

pub(crate) fn time_value(t: i64) -> Bytes {
    Bytes::copy_from_slice(&t.to_be_bytes())
}

pub(crate) fn decode_time(kind: &str, v: &[u8]) -> Result<i64> {
    <[u8; 8]>::try_from(v)
        .map(i64::from_be_bytes)
        .map_err(|_| Error::Other(format!("corrupt {kind} row")))
}

fn decode_doom(v: &[u8]) -> Result<(i64, Doom)> {
    decode_doom_of(BLOB_DOOM, v)
}

/// A doom row of `kind` (`blob-doom-v1` or `cs-doom-v1`): the condemnation
/// time it answers and its state.
pub(crate) fn decode_doom_of(kind: &str, v: &[u8]) -> Result<(i64, Doom)> {
    let bad = || Error::Other(format!("corrupt {kind} row"));
    let (t, state) = v.split_at_checked(8).ok_or_else(bad)?;
    let doom = match state {
        [0] => Doom::Deleting,
        [1] => Doom::Abandoned,
        [2] => Doom::Deleted,
        _ => return Err(bad()),
    };
    Ok((decode_time(kind, t)?, doom))
}

/// Decode a GC row of `kind` into its time and, for `blob-doom-v1`, its state
/// byte. Public only so the fuzz harness can reach the private decoders.
#[doc(hidden)]
pub fn decode_row(kind: &str, v: &[u8]) -> Result<(i64, Option<u8>)> {
    if kind == BLOB_DOOM_SEEN {
        return decode_seen(v)
            .map(|(_, at)| (at, None))
            .ok_or_else(|| Error::Other(format!("corrupt {kind} row")));
    }
    if kind == BLOB_DOOM || kind == crate::changeset_gc::CS_DOOM {
        let (t, d) = decode_doom_of(kind, v)?;
        Ok((t, Some(d as u8)))
    } else {
        Ok((decode_time(kind, v)?, None))
    }
}

pub(crate) fn doom_value(epoch: i64, state: Doom) -> Bytes {
    let mut v = epoch.to_be_bytes().to_vec();
    v.push(state as u8);
    Bytes::from(v)
}

/// Blob bytes that would share an address with a tree or other object are
/// refused: the store keeps whichever was written first, so the object
/// would read back as corrupt (ADR 0041).
pub fn refuse_object_preimage(data: &[u8]) -> Result<()> {
    if leep_core::hash::is_object_preimage(data) {
        return Err(Error::Invalid(
            "blob starts with \"leep:\" and a NUL-terminated kind, a prefix reserved \
             for Leep's own objects (ADR 0041)"
                .into(),
        ));
    }
    Ok(())
}

impl Repo {
    /// The subset of `hashes` the caller must upload. A condemned blob counts
    /// as missing and is not claimed. Every other stored hash is claimed
    /// first (see [`BLOB_CLAIM`]), so a concurrent GC cannot delete a blob a
    /// client was just told it may reuse.
    ///
    /// Done in phases, each for every hash before the next starts, so each
    /// hash's fence is still read before its existence and both before its
    /// claim: the condemnation rows in batched reads, the full fence of the few
    /// that have one [`FENCES_IN_FLIGHT`] at a time, existence in one
    /// `contains_many`, the claims in one batch.
    pub async fn missing_blobs(&self, hashes: &[Hash]) -> Result<Vec<Hash>> {
        let now = time_value(unix_now());
        // Large requests read in chunks over several connections. A failed
        // chunk reads its fences singly.
        let chunks: Vec<&[Hash]> = hashes.chunks(CONDEMNED_READ_CHUNK).collect();
        let mut maybe_condemned = Vec::with_capacity(hashes.len());
        for group in chunks.chunks(CONDEMNED_READS_IN_FLIGHT) {
            let mut reads = Vec::with_capacity(group.len());
            for chunk in group {
                reads.push(self.meta().get_derived_many(BLOB_CONDEMNED, chunk));
            }
            for (chunk, rows) in group.iter().zip(join_all(reads).await) {
                match rows {
                    Ok(rows) => maybe_condemned.extend(rows.iter().map(Option::is_some)),
                    Err(_) => maybe_condemned.extend(std::iter::repeat_n(true, chunk.len())),
                }
            }
        }
        let maybe: Vec<usize> = maybe_condemned
            .into_iter()
            .enumerate()
            .filter(|(_, m)| *m)
            .map(|(i, _)| i)
            .collect();
        let mut blocked = vec![false; hashes.len()];
        for chunk in maybe.chunks(FENCES_IN_FLIGHT) {
            let mut reads = Vec::with_capacity(chunk.len());
            for &i in chunk {
                reads.push(self.fence_state(&hashes[i]));
            }
            let fences = try_join_all(reads).await?;
            for (&i, f) in chunk.iter().zip(fences) {
                blocked[i] = f.blocked();
            }
        }
        // Fence first, then existence: see `check_reusable`.
        let ask: Vec<Hash> = hashes
            .iter()
            .zip(&blocked)
            .filter(|(_, b)| !**b)
            .map(|(h, _)| *h)
            .collect();
        let present = self.blobs().contains_many(&ask).await?;
        if present.len() != ask.len() {
            return Err(Error::Storage(format!(
                "contains_many answered {} of {} hashes",
                present.len(),
                ask.len()
            )));
        }
        let mut present = present.into_iter();
        let mut missing = Vec::new();
        let mut claims = Vec::new();
        for (h, b) in hashes.iter().zip(blocked) {
            if b || !present.next().unwrap_or(false) {
                missing.push(*h);
            } else {
                claims.push(DerivedRow::new(BLOB_CLAIM, *h, now.clone()));
            }
        }
        self.meta().put_derived_many(&claims).await?;
        Ok(missing)
    }

    /// Store an uploaded blob and claim it. Rescues a condemned blob.
    /// Refuses bytes that would take an object's address (ADR 0041).
    ///
    /// The claim is written alongside the condemnation read rather than
    /// after it: both follow the blob write, which is all the rescue needs,
    /// and the claim only keeps `condemn` from picking the blob, which its
    /// fresh modification time does anyway until the claim lands.
    pub async fn put_blob(&self, data: Bytes) -> Result<Hash> {
        let h = Hash::of_blob(&data);
        self.put_blob_hashed(h, data).await?;
        Ok(h)
    }

    /// [`Repo::put_blob`] for bytes whose hash the caller has already
    /// checked to be `h`, so a large upload is hashed once, where the caller
    /// chose to. Public for the server crate; a wrong `h` would store bytes
    /// under another blob's name, which debug builds check.
    pub async fn put_blob_hashed(&self, h: Hash, data: Bytes) -> Result<()> {
        debug_assert_eq!(Hash::of_blob(&data), h, "put_blob_hashed with a wrong hash");
        refuse_object_preimage(&data)?;
        self.blobs().put_with_hash(h, data.clone()).await?;
        let (condemned, claimed) = tokio::join!(
            self.condemned_row(&h),
            self.meta()
                .put_derived(BLOB_CLAIM, &h, time_value(unix_now()))
        );
        claimed?;
        if let Some(c) = condemned? {
            self.rescue(h, data, c).await?;
        }
        Ok(())
    }

    /// [`Repo::put_blob`] for several blobs: their condemnations are read in
    /// one batch after all of them are written, and their claims written in
    /// one batch after that. Returns their hashes in order.
    pub async fn put_blobs(&self, data: Vec<Bytes>) -> Result<Vec<Hash>> {
        let items: Vec<(Hash, Bytes)> = data.into_iter().map(|d| (Hash::of_blob(&d), d)).collect();
        self.put_claimed(items).await
    }

    /// A client's batch of blobs (`POST /v1/blobs/upload`, ADR 0134), each
    /// with the hash the client says it has. Every hash is checked, and
    /// every blob refused or accepted, before the first write, so a bad
    /// batch stores nothing. Then each blob is stored, rescued and claimed
    /// exactly as [`Repo::put_blob`] does it, so GC treats a blob sent in a
    /// batch as it treats one sent alone. Returns how many were stored.
    pub async fn put_blob_batch(&self, items: Vec<(Hash, Bytes)>) -> Result<usize> {
        let n = items.len();
        // Hashing 8 MiB takes milliseconds: off the async workers.
        let items = tokio::task::spawn_blocking(move || {
            for (h, d) in &items {
                if Hash::of_blob(d) != *h {
                    return Err(Error::Invalid(format!(
                        "blob {h}: body does not hash to it"
                    )));
                }
            }
            Ok(items)
        })
        .await
        .map_err(|e| Error::Other(format!("hashing a blob batch: {e}")))??;
        self.put_claimed(items).await?;
        Ok(n)
    }

    /// Store `items` (each blob with its own hash) through
    /// [`Repo::put_rescuing_many`] and claim them in one batch.
    async fn put_claimed(&self, items: Vec<(Hash, Bytes)>) -> Result<Vec<Hash>> {
        for (_, d) in &items {
            refuse_object_preimage(d)?;
        }
        let hashes: Vec<Hash> = items.iter().map(|(h, _)| *h).collect();
        self.put_rescuing_many(items, &[]).await?;
        let now = time_value(unix_now());
        let claims: Vec<DerivedRow> = hashes
            .iter()
            .map(|h| DerivedRow::new(BLOB_CLAIM, *h, now.clone()))
            .collect();
        self.meta().put_derived_many(&claims).await?;
        Ok(hashes)
    }

    /// Store blobs such that GC cannot delete them afterwards without the
    /// caller noticing. Every server-side write of a blob that a changeset
    /// may reference goes through here or [`Repo::put_blob`].
    ///
    /// Every blob is written before the condemnation rows are read, in one
    /// batch, so each blob's write precedes its own check. A condemned one
    /// is rescued: write the rescue, then read the delete handshake; collect
    /// writes the handshake and then reads the rescue, so either collect
    /// abandons the delete or this call sees it and waits.
    ///
    /// The blobs, and the stored copies of `named`, are then made durable
    /// ([`leep_core::BlobStore::flush_blobs`]) alongside that read, in one
    /// call and without waiting for other requests' writes: callers store
    /// something that names them next.
    ///
    /// The blobs are written with one [`leep_core::BlobStore::put_many`], so
    /// a store may write them as one pack (ADR 0068); the blobs it reports
    /// durable are left out of the flush. Either way every blob is durable
    /// and readable before its condemnation is read.
    pub(crate) async fn put_rescuing_many(
        &self,
        items: Vec<(Hash, Bytes)>,
        named: &[Hash],
    ) -> Result<()> {
        self.put_rescuing(items, named, true).await
    }

    /// [`Repo::put_rescuing_many`] writing each blob on its own (loose on
    /// stores that pack batches): a create's few tree nodes, which as packs
    /// would make a pack per create, each for the background repack to
    /// merge again (ADR 0068). The last item, a tree's root, is written
    /// only once the others are written and flushed: a stored root vouches
    /// for its whole tree (ADR 0069), so neither a failed write nor a crash
    /// may leave it without its nodes.
    pub(crate) async fn put_rescuing_many_loose(
        &self,
        items: Vec<(Hash, Bytes)>,
        named: &[Hash],
    ) -> Result<()> {
        self.put_rescuing(items, named, false).await
    }

    async fn put_rescuing(
        &self,
        items: Vec<(Hash, Bytes)>,
        named: &[Hash],
        pack: bool,
    ) -> Result<()> {
        // Durable already: what a pack holds, or the nodes flushed before
        // their root.
        let packed: HashSet<Hash> = if pack {
            self.blobs()
                .put_many(items.clone())
                .await?
                .into_iter()
                .collect()
        } else {
            let (last, rest) = match items.split_last() {
                Some((last, rest)) => (Some(last), rest),
                None => (None, &items[..]),
            };
            for chunk in rest.chunks(LOOSE_WRITES_IN_FLIGHT) {
                let writes: Vec<_> = chunk
                    .iter()
                    .map(|(h, d)| self.blobs().put_with_hash(*h, d.clone()))
                    .collect();
                try_join_all(writes).await?;
            }
            // The others' directory entries are synced before the root is
            // written, so no reordering below us can leave a root without
            // its nodes.
            let early: Vec<Hash> = rest.iter().map(|(h, _)| *h).collect();
            if last.is_some() && !early.is_empty() {
                self.blobs().flush_blobs(&early).await?;
            }
            if let Some((h, d)) = last {
                self.blobs().put_with_hash(*h, d.clone()).await?;
            }
            early.into_iter().collect()
        };
        let hashes: Vec<Hash> = items.iter().map(|(h, _)| *h).collect();
        let mut to_flush: Vec<Hash> = hashes
            .iter()
            .filter(|h| !packed.contains(h))
            .copied()
            .collect();
        to_flush.extend_from_slice(named);
        let (batch, flushed) = tokio::join!(
            self.meta().get_derived_many(BLOB_CONDEMNED, &hashes),
            async {
                if to_flush.is_empty() {
                    Ok(())
                } else {
                    self.blobs().flush_blobs(&to_flush).await
                }
            }
        );
        flushed?;
        let mut rescued = Vec::new();
        for (i, (hash, data)) in items.into_iter().enumerate() {
            let row = match &batch {
                Ok(rows) => rows[i]
                    .as_ref()
                    .map(|v| decode_time(BLOB_CONDEMNED, v))
                    .transpose()?,
                // As with every batched read, a failed batch is read singly.
                Err(_) => self.condemned_row(&hash).await?,
            };
            if let Some(c) = row {
                self.rescue(hash, data, c).await?;
                rescued.push(hash);
            }
        }
        if !rescued.is_empty() {
            // A rescue may have written the blob again.
            self.blobs().flush_blobs(&rescued).await?;
        }
        Ok(())
    }

    /// The part of [`Repo::put_rescuing_many`] after a blob is written and
    /// found condemned at `c`.
    async fn rescue(&self, hash: Hash, data: Bytes, c: i64) -> Result<()> {
        self.meta()
            .put_derived(BLOB_RESCUE, &hash, time_value(c))
            .await?;
        let mut waited = Duration::ZERO;
        loop {
            match self.fence_state(&hash).await?.doom_state() {
                Some(Doom::Deleting) if waited >= DOOM_WAIT => {
                    return Err(Error::Conflict(format!(
                        "blob {hash} is being garbage collected; retry"
                    )));
                }
                Some(Doom::Deleting) => {
                    tokio::time::sleep(DOOM_POLL).await;
                    waited += DOOM_POLL;
                }
                // The delete finished after our write; write again. No second
                // delete can start for this condemnation: the rescue stands.
                Some(Doom::Deleted) => return self.blobs().put_with_hash(hash, data).await,
                _ => return Ok(()),
            }
        }
    }

    /// Reject `content` if it is condemned or being deleted. Call before
    /// checking that the blob exists: a delete that finished before this read
    /// shows as missing, and one that starts later must first see the rescue
    /// (ADR 0012).
    pub(crate) async fn check_reusable(&self, content: &Hash, what: &str) -> Result<()> {
        if self.fence_state(content).await?.blocked() {
            return Err(Error::Invalid(format!("missing blob {content} for {what}")));
        }
        Ok(())
    }

    async fn condemned_row(&self, hash: &Hash) -> Result<Option<i64>> {
        self.meta()
            .get_derived(BLOB_CONDEMNED, hash)
            .await?
            .map(|v| decode_time(BLOB_CONDEMNED, &v))
            .transpose()
    }

    /// Reads from durable meta only; a stale answer here loses blobs.
    /// Whether a blob GC condemnation of `hash` stands now: condemned and
    /// not rescued since, or a delete of it may be in flight. A rescued
    /// condemnation (an upload, or collect finding the blob live) is
    /// clear, though its row stays.
    pub(crate) async fn blob_condemned_now(&self, hash: &Hash) -> Result<bool> {
        Ok(self.fence_state(hash).await?.blocked())
    }

    async fn fence_state(&self, hash: &Hash) -> Result<BlobFence> {
        let Some(condemned) = self.condemned_row(hash).await? else {
            return Ok(BlobFence::default());
        };
        let rescued = self
            .meta()
            .get_derived(BLOB_RESCUE, hash)
            .await?
            .map(|v| decode_time(BLOB_RESCUE, &v))
            .transpose()?;
        let doom = self
            .meta()
            .get_derived(BLOB_DOOM, hash)
            .await?
            .map(|v| decode_doom(&v))
            .transpose()?;
        Ok(BlobFence {
            condemned: Some(condemned),
            rescued,
            doom,
        })
    }

    /// Close a "deleting" announcement left by a collect that died. Either
    /// the blob is gone, or it was rescued (an upload stored it again, or a
    /// changeset names it). Otherwise uploads of the hash would be refused
    /// until a later run settled it. Not for a blob still stored and
    /// condemned: that one is deleted, by this run or a later one. Only after
    /// [`Leftovers::wait`](crate::gc_lease::Leftovers::wait).
    ///
    /// "Deleted", not "abandoned": the dead run's delete may have come after
    /// the bytes of an upload that still waits, which then writes them again.
    ///
    /// Into `deleted`, the blobs this run says are deleted, so that its prune
    /// keeps the rows that upload is about to read.
    async fn settle_doom(
        &self,
        hash: &Hash,
        state: &BlobFence,
        deleted: &mut HashSet<Hash>,
    ) -> Result<()> {
        if let (Some(c), Some(Doom::Deleting)) = (state.condemned, state.doom_state()) {
            self.meta()
                .put_derived(BLOB_DOOM, hash, doom_value(c, Doom::Deleted))
                .await?;
            deleted.insert(*hash);
        }
        Ok(())
    }

    async fn claimed_since(&self, hash: &Hash, cutoff: i64) -> Result<bool> {
        Ok(match self.meta().get_derived(BLOB_CLAIM, hash).await? {
            Some(v) => <[u8; 8]>::try_from(v.as_ref())
                .map(|b| i64::from_be_bytes(b) >= cutoff)
                // An unreadable claim errs on the side of keeping the blob.
                .unwrap_or(true),
            None => false,
        })
    }
}

#[derive(Clone, Debug)]
pub struct GcOptions {
    /// Unreferenced blobs modified or claimed within this window before the
    /// run started are not condemned. Zero disables the protection, including
    /// for blobs whose modification time is unknown. Must exceed the longest
    /// time a client takes from upload to commit and the servers' request
    /// timeout.
    pub grace: Duration,
    /// Collect deletes only condemnations at least this old. Must exceed the
    /// servers' request timeout plus clock skew (ADR 0012).
    pub fence: Duration,
    /// Allow a zero fence. Only safe with no server running.
    pub unsafe_no_fence: bool,
    /// Report what would be condemned or deleted without writing anything.
    pub dry_run: bool,
    /// Also keep the trees of changesets the changeset sweep deleted within
    /// this long, for backups that snapshotted them (ADR 0059 section 6),
    /// with either mark. `None` keeps none; `leep-server gc --full`
    /// requires it.
    pub backup_fence: Option<Duration>,
}

impl Default for GcOptions {
    fn default() -> Self {
        GcOptions {
            grace: Duration::from_secs(24 * 3600),
            fence: Duration::from_secs(10 * 60),
            unsafe_no_fence: false,
            dry_run: false,
            backup_fence: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CondemnReport {
    /// Stored changesets listed.
    pub changesets_scanned: u64,
    /// Changesets whose blobs and trees this run walked: all of them in a
    /// full mark, those no earlier run marked otherwise.
    pub changesets_walked: u64,
    /// Distinct blobs and tree nodes this run walked and found referenced.
    /// In a full mark, every referenced one.
    pub marked: u64,
    /// Listed blobs found referenced through the record of an earlier run's
    /// mark rather than walked again.
    pub marked_earlier: u64,
    /// Nodes of kept trees (deleted changesets' trees, kept until the backup
    /// fence passes) the mark could not find: blobs only they reach are not
    /// marked. Zero unless something deleted or damaged such a node.
    pub kept_tree_nodes_missing: u64,
    /// Root trees the mark computed for changesets without a stored
    /// `root_tree` row (ADR 0033): each costs an apply of the changeset's
    /// changes, every run, until `repair rederive --kind root_tree
    /// --missing` stores the rows.
    pub roots_computed: u64,
    pub blobs_scanned: u64,
    /// Blobs newly condemned, or that would be in a dry run.
    pub condemned: u64,
    pub condemned_bytes: u64,
    /// Candidates already condemned by an earlier run and not rescued since;
    /// their original condemnation time stands.
    pub already_condemned: u64,
    /// Unreferenced blobs kept because they are younger than the grace window.
    pub kept_by_grace: u64,
    /// Unreferenced blobs kept because the store reports no modification time.
    pub kept_unknown_mtime: u64,
    /// Unreferenced old blobs kept because a client was recently told they
    /// exist and may be about to reference them.
    pub kept_by_claim: u64,
    /// Live mark segments after this run (ADR 0103). They are not counted
    /// in `blobs_scanned`.
    pub mark_segments: u64,
    /// Retired mark segments newly condemned. Not counted in `condemned`.
    pub segments_condemned: u64,
    /// Live derived segments (ADR 0104); their blobs are never condemned
    /// and not counted in `blobs_scanned`.
    pub derived_segments: u64,
    /// Blobs of retired derived segments newly condemned. Not counted in
    /// `condemned`.
    pub derived_segments_condemned: u64,
    /// Unreferenced blobs kept because they start like a derived segment
    /// while a family's manifest does not decode (live or retired unknown).
    pub kept_derived_unknown: u64,
    /// Families whose derived segment manifest does not decode.
    pub damaged_derived_manifests: Vec<&'static str>,
    /// Expired [`BLOB_CLAIM`] rows deleted: claims older than the grace
    /// window plus the fence, which no condemn honours any more. Zero in a
    /// dry run.
    pub claims_pruned: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CollectReport {
    pub changesets_scanned: u64,
    pub changesets_walked: u64,
    pub marked: u64,
    /// As [`CondemnReport::kept_tree_nodes_missing`].
    pub kept_tree_nodes_missing: u64,
    /// As [`CondemnReport::roots_computed`].
    pub roots_computed: u64,
    pub blobs_scanned: u64,
    /// Condemnations at least a fence old that this run examined.
    pub condemned: u64,
    /// Condemnations younger than the fence, left for a later run.
    pub fence_pending: u64,
    /// Condemned blobs a newer upload rescued (a rescue row exists).
    pub rescued_by_claim: u64,
    /// Condemned blobs a changeset stored since now references.
    pub rescued_by_reference: u64,
    /// Condemned blobs whose store modification time is newer than the
    /// condemnation, i.e. written again by something that records no rescue.
    pub rescued_by_upload: u64,
    /// Blobs deleted, or that would be in a dry run.
    pub deleted: u64,
    pub deleted_bytes: u64,
    /// Live mark segments after this run (ADR 0103). Segments are not
    /// counted in the fields above.
    pub mark_segments: u64,
    /// Retired mark segments deleted, or that would be in a dry run.
    pub segments_deleted: u64,
    /// Blobs whose fence rows (condemnation, rescue, doom, doom-seen) this
    /// run deleted: blobs a collect first saw deleted more than
    /// [`FENCE_ROW_RETENTION`] ago.
    pub fence_rows_pruned: u64,
    /// Blobs an earlier collect deleted and died before saying so; uploads
    /// of them were told to retry until this run settled it.
    pub finished_from_earlier: u64,
    /// Live derived segments (ADR 0104).
    pub derived_segments: u64,
    /// Blobs of retired derived segments deleted, or that would be in a dry
    /// run. Not counted in `deleted`.
    pub derived_segments_deleted: u64,
    /// Condemned blobs kept because they start like a derived segment while
    /// a family's manifest does not decode (rescued like referenced ones).
    pub kept_derived_unknown: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub condemn: CondemnReport,
    /// Default (all zero) for a dry run, which never collects.
    pub collect: CollectReport,
}

/// Condemn, wait out the fence, then collect, marking incrementally.
pub async fn run(repo: &Repo, opts: &GcOptions, clock: &dyn Clock) -> Result<GcReport> {
    run_with(repo, opts, Mark::Incremental, clock).await
}

/// [`run`] with a choice of mark. A full mark applies to both phases.
pub async fn run_with(
    repo: &Repo,
    opts: &GcOptions,
    mode: Mark,
    clock: &dyn Clock,
) -> Result<GcReport> {
    check_fence(opts)?;
    let condemn = condemn_with(repo, opts, mode, clock).await?;
    if opts.dry_run {
        return Ok(GcReport {
            condemn,
            collect: CollectReport::default(),
        });
    }
    clock.sleep(opts.fence).await;
    let collect = collect_with(repo, opts, mode, clock).await?;
    Ok(GcReport { condemn, collect })
}

fn check_fence(opts: &GcOptions) -> Result<()> {
    if opts.fence.is_zero() && !opts.unsafe_no_fence && !opts.dry_run {
        return Err(Error::Invalid(
            "a zero fence can lose blobs while servers run; pass a positive fence \
             (longer than the servers' request timeout) or --unsafe-no-fence"
                .into(),
        ));
    }
    Ok(())
}

fn secs(d: Duration) -> i64 {
    i64::try_from(d.as_secs()).unwrap_or(i64::MAX)
}

/// How a run finds the referenced blobs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mark {
    /// Walk only changesets no earlier run recorded as marked, and stop at
    /// tree nodes an earlier run marked (ADR 0033).
    #[default]
    Incremental,
    /// Walk every stored changeset and tree, ignoring and then rewriting the
    /// record earlier runs left.
    Full,
}

/// Derived-data kind recording what earlier marks covered (ADR 0033). Keyed
/// by a changeset id, a tree node hash or a blob hash; the value is
/// [`MARK_VALUE`]. A row says the object is referenced by a stored
/// changeset, and was written only after rows for everything below it: a
/// changeset's row after its `Modify` contents and root tree, a tree node's
/// after its entries. So a row always vouches for the whole closure under it,
/// and a run may stop walking there. No longer written (ADR 0103): read as
/// marks until the mark manifest says the rows are retired.
pub const GC_MARK: &str = "gc-mark-v1";

/// The only value a [`GC_MARK`] row is written with.
const MARK_VALUE: &[u8] = &[1];

/// Whether a row is there. Its value is not consulted: only marks are ever
/// written, so a present row whose value reads wrong is a damaged read of a
/// mark. Reading it as no row would let a damaged read in condemn and
/// another in collect delete a referenced blob; reading it as a mark only
/// keeps one. `verify` reports the bad value.
fn is_mark(v: &Option<Bytes>) -> bool {
    v.is_some()
}

/// Check a [`GC_MARK`] row's value. Public for verification and the fuzz
/// harness.
#[doc(hidden)]
pub fn decode_mark(v: &[u8]) -> Result<()> {
    if v == MARK_VALUE {
        Ok(())
    } else {
        Err(Error::Other(format!("corrupt {GC_MARK} row")))
    }
}

#[derive(Default)]
struct MarkStats {
    changesets_scanned: u64,
    changesets_walked: u64,
    /// Nodes of kept trees (deleted changesets' trees, kept until the
    /// backup fence passes) that were not found: what only they reach is
    /// not marked.
    kept_tree_nodes_missing: u64,
    /// Roots computed for changesets without a stored `root_tree` row.
    roots_computed: u64,
    /// `root_tree` rows that did not decode; their roots were computed.
    root_rows_undecodable: u64,
}

/// What a mark found: the objects this run walked, plus, when it trusted the
/// record of earlier runs, that record for everything else.
struct Marked {
    walked: HashSet<Hash>,
    record: MarkRecord,
}

impl Marked {
    /// Whether each of `hashes` is referenced by a stored changeset: walked
    /// by this run, in a trusted segment, or (until they are retired) with a
    /// `gc-mark-v1` row, read in one batch. Also returns how many were known
    /// only from earlier runs.
    async fn which(&self, repo: &Repo, hashes: &[Hash]) -> Result<(Vec<bool>, u64)> {
        let mut out: Vec<bool> = hashes.iter().map(|h| self.walked.contains(h)).collect();
        let mut earlier = 0;
        for (h, m) in hashes.iter().zip(out.iter_mut()) {
            if !*m && self.record.contains(h) {
                *m = true;
                earlier += 1;
            }
        }
        if !self.record.rows {
            return Ok((out, earlier));
        }
        let ask: Vec<Hash> = hashes
            .iter()
            .zip(&out)
            .filter(|(_, m)| !**m)
            .map(|(h, _)| *h)
            .collect();
        if ask.is_empty() {
            return Ok((out, earlier));
        }
        let rows = repo.meta().get_derived_many(GC_MARK, &ask).await?;
        // The rows may have been retired and deleted since this run loaded
        // the record, if it outlived its lease: then "no row" means nothing.
        self.record.recheck(repo).await?;
        let from_rows: HashSet<Hash> = ask
            .into_iter()
            .zip(rows)
            .filter(|(_, v)| is_mark(v))
            .map(|(h, _)| h)
            .collect();
        for (h, m) in hashes.iter().zip(out.iter_mut()) {
            *m = *m || from_rows.contains(h);
        }
        Ok((out, earlier + from_rows.len() as u64))
    }
}

/// Marks waiting to be published, in the order that keeps every mark's
/// closure published first (post-order). Published as a segment every
/// [`CHECKPOINT_MARKS`](crate::gc_segments::CHECKPOINT_MARKS) marks and at
/// the end: a segment holds a prefix of the run's marks, so a crash never
/// leaves a mark without the marks below it (ADR 0103).
struct MarkWriter<'a> {
    repo: &'a Repo,
    lease: &'a Option<crate::gc_lease::GcLease>,
    write: bool,
    pending: Vec<Hash>,
    record: MarkRecord,
}

impl MarkWriter<'_> {
    async fn push(&mut self, key: Hash) -> Result<()> {
        if !self.write {
            return Ok(());
        }
        self.pending.push(key);
        if self.pending.len() >= crate::gc_segments::checkpoint_marks() {
            self.flush().await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<()> {
        let marks = std::mem::take(&mut self.pending);
        self.record.publish(self.repo, self.lease, marks).await
    }

    /// Which of `hashes` earlier runs marked. Segments are in memory and
    /// always asked; rows only when `rows` (a first run's pages skip them:
    /// not asking is always safe).
    async fn known(&self, rows: bool, hashes: &[Hash]) -> Result<HashSet<Hash>> {
        let mut out: HashSet<Hash> = hashes
            .iter()
            .filter(|h| self.record.contains(h))
            .copied()
            .collect();
        if rows && self.record.rows {
            let ask: Vec<Hash> = hashes
                .iter()
                .filter(|h| !out.contains(*h))
                .copied()
                .collect();
            out.extend(marked_rows(self.repo, &ask).await?);
        }
        Ok(out)
    }
}

/// Which of `hashes` have a `gc-mark-v1` row.
async fn marked_rows(repo: &Repo, hashes: &[Hash]) -> Result<HashSet<Hash>> {
    if hashes.is_empty() {
        return Ok(HashSet::new());
    }
    let rows = repo.meta().get_derived_many(GC_MARK, hashes).await?;
    Ok(hashes
        .iter()
        .zip(rows)
        .filter(|(_, v)| is_mark(v))
        .map(|(h, _)| *h)
        .collect())
}

/// Every blob and tree node referenced by any stored changeset: those this
/// run walks, plus (incrementally) those earlier runs recorded. Any error
/// aborts before anything is condemned or deleted, so an incomplete mark
/// never loses a blob. Unless `write` is false, records what it walked for
/// the next run as segments (ADR 0103).
async fn mark(
    repo: &Repo,
    mode: Mark,
    write: bool,
    stats: &mut MarkStats,
    extra_roots: &[Hash],
    lease: &Option<crate::gc_lease::GcLease>,
) -> Result<Marked> {
    let record = MarkRecord::load(repo, mode == Mark::Incremental, write).await?;
    // A damaged manifest makes even an incremental run trust nothing.
    let trust = mode == Mark::Incremental && record.trusts_earlier();
    let mut walked: HashSet<Hash> = HashSet::new();
    let mut derived_roots: HashMap<ChangesetId, ComputedRoot> = HashMap::new();
    let mut out = MarkWriter {
        repo,
        lease,
        write,
        pending: Vec::new(),
        record,
    };
    let mut after: Option<ChangesetId> = None;
    loop {
        let page = repo.meta().list_changesets(after, PAGE).await?;
        let Some(last) = page.last().copied() else {
            break;
        };
        after = Some(last);
        stats.changesets_scanned += page.len() as u64;
        let keys: Vec<Hash> = page.iter().map(|id| id.0).collect();
        let covered = if trust {
            out.known(true, &keys).await?
        } else {
            HashSet::new()
        };
        let todo: Vec<ChangesetId> = page
            .into_iter()
            .filter(|id| !covered.contains(&id.0))
            .collect();
        if todo.is_empty() {
            continue;
        }
        // A page with nothing covered is a first run (or close to one): its
        // trees are almost all new, so asking the rows about them would only
        // add reads. Not asking is always safe.
        let check = trust && !covered.is_empty();
        stats.changesets_walked += todo.len() as u64;
        let changesets = repo.meta().get_changesets(&todo).await?;
        let roots = mark_roots(repo, &todo, &mut derived_roots, stats).await?;
        let mut tops: Vec<Hash> = Vec::new();
        for cs in changesets.iter().flatten() {
            for change in cs.changes.values() {
                if let FileChange::Modify { content, .. } = change {
                    tops.push(*content);
                }
            }
        }
        tops.extend(roots.iter().map(|r| r.0));
        tops.retain(|h| !walked.contains(h));
        tops.sort_unstable();
        tops.dedup();
        let known = if trust {
            out.known(check, &tops).await?
        } else {
            HashSet::new()
        };
        for ((id, cs), (root, scope)) in todo.iter().zip(changesets).zip(roots) {
            let cs = cs.ok_or_else(|| Error::NotFound(format!("changeset {id}")))?;
            for change in cs.changes.values() {
                if let FileChange::Modify { content, .. } = change {
                    if !known.contains(content) && walked.insert(*content) {
                        out.push(*content).await?;
                    }
                }
            }
            if !known.contains(&root) {
                let walk = walk_tree(repo, root, trust, check, None, &mut walked, &mut out);
                match scope {
                    // A stored row, or a root computed above a changeset
                    // with one: the nodes `mark_roots` did not store are
                    // that changeset's, derived under it. Under `id` itself
                    // a computed root would be derived again and its row
                    // stored.
                    RootScope::Under(c) => Repo::under(&[c], Box::pin(walk)).await?,
                    // Computed from a root changeset's empty tree: every
                    // node was stored by the apply, so a miss fails the mark.
                    RootScope::Stored => Repo::under_no_changeset(Box::pin(walk)).await?,
                }
            }
            out.push(id.0).await?;
        }
    }
    out.flush().await?;
    out.record.finish(repo, lease).await?;
    // Trees of recently deleted changesets, kept but not recorded: they
    // are live only until the backup fence passes.
    out.write = false;
    for root in extra_roots {
        if walked.contains(root) {
            continue;
        }
        // Stopping at marked nodes is safe: a marked node is kept anyway.
        // The changeset is deleted: a node of its tree whose origin the
        // caches lost is derived only if the climb through them finds a
        // holder, else it is not found.
        //
        // Any NotFound (a transient one too) skips that node and the walk
        // goes on with the rest of its stack, so one node an earlier full
        // collect deleted (or damage) loses only what is below it; before,
        // one ended the whole walk. It stays in `walked`,
        // unmarked; that hides no live node. Every stored changeset's walk
        // ran above and failed the whole mark on any error. These walks
        // come last and record nothing (`out.write` is off), so `walked`
        // ends with this run and no incremental run trusts it. And the
        // changeset sweep stores a doomed changeset's unstored tree before
        // it deletes the changeset (`store_unstored_trees`).
        let missing = &mut stats.kept_tree_nodes_missing;
        let walk = walk_tree(
            repo,
            *root,
            trust,
            trust,
            Some(missing),
            &mut walked,
            &mut out,
        );
        Repo::under_no_changeset(Box::pin(walk)).await?;
    }
    if stats.roots_computed > ROOTS_COMPUTED_WARN {
        tracing::warn!(
            roots = stats.roots_computed,
            "the mark computed many root trees with no stored root_tree row, at an apply \
             each, every run; `leep-server repair rederive --kind root_tree --missing` \
             stores them"
        );
    }
    if stats.kept_tree_nodes_missing > 0 {
        tracing::warn!(
            nodes = stats.kept_tree_nodes_missing,
            "kept trees of deleted changesets have nodes that are gone; blobs only those \
             nodes reach are not marked and may be collected before the backup fence passes"
        );
    }
    Ok(Marked {
        walked,
        record: out.record,
    })
}

/// Above this many computed roots in one run, the mark warns: each is an
/// apply, every run, until the rows are stored.
const ROOTS_COMPUTED_WARN: u64 = 1000;

/// Where the unstored nodes of a mark root are derived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootScope {
    /// Under this changeset, which has a `root_tree` row: the root's own
    /// changeset when that row is the root, else the nearest first-parent
    /// ancestor with one, whose tree the computed root shares what its
    /// changes did not touch.
    Under(ChangesetId),
    /// Nowhere: the root was computed up from a root changeset's empty tree
    /// and the applies stored every node of it.
    Stored,
}

/// A root this run computed, and where its unstored nodes are derived.
type ComputedRoot = (Hash, RootScope);

/// The root trees of `ids` for the mark, each with where the walk reads its
/// unstored nodes. A stored `root_tree` row is used as it is. For a
/// changeset without one, its changes are applied to its first parent's
/// root, found the same way down the first-parent chain to a changeset
/// with a row (the anchor) or a root changeset. The nodes an apply builds
/// are stored, as `apply_changes` stores them: they are content-addressed
/// and rescued. No `root_tree` row is stored, so a root computed from a
/// read that decoded but was wrong lives for this run only, instead of
/// becoming a row that later runs, `land` and every reader trust. `memo`
/// holds the roots this run computed.
///
/// An apply stores only the nodes it builds: what the changes did not touch
/// is the anchor's, and with no changes the root is the anchor's own tree,
/// which ADR 0069 may not have stored. So every apply above an anchor, and
/// the walk of its result, read under the anchor.
async fn mark_roots(
    repo: &Repo,
    ids: &[ChangesetId],
    memo: &mut HashMap<ChangesetId, ComputedRoot>,
    stats: &mut MarkStats,
) -> Result<Vec<ComputedRoot>> {
    use crate::derived::{decode_hash, DerivedKind, RootTree};
    let keys: Vec<Hash> = ids.iter().map(|id| id.0).collect();
    let rows = repo.meta().get_derived_many(RootTree::NAME, &keys).await?;
    let mut out = Vec::with_capacity(ids.len());
    for (id, row) in ids.iter().zip(rows) {
        match row.as_deref().map(decode_hash) {
            Some(Ok(h)) => {
                out.push((h, RootScope::Under(*id)));
                continue;
            }
            Some(Err(e)) => undecodable_root_row(stats, id, &e),
            None => {}
        }
        if let Some(r) = memo.get(id) {
            out.push(*r);
            continue;
        }
        // Down the first parents to a known root, iteratively: a chain
        // without rows may be long. Each changeset is read once.
        let mut chain: Vec<(ChangesetId, Changeset)> = Vec::new();
        let mut at = *id;
        let (mut base, scope) = loop {
            let cs = repo
                .meta()
                .get_changeset(&at)
                .await?
                .ok_or_else(|| Error::NotFound(format!("changeset {at}")))?;
            let parent = cs.parents.first().copied();
            chain.push((at, cs));
            let Some(p) = parent else {
                break (TreeNode::empty_hash(), RootScope::Stored);
            };
            if let Some(r) = memo.get(&p) {
                break *r;
            }
            if let Some(v) = repo.meta().get_derived(RootTree::NAME, &p.0).await? {
                match decode_hash(&v) {
                    Ok(h) => break (h, RootScope::Under(p)),
                    Err(e) => undecodable_root_row(stats, &p, &e),
                }
            }
            at = p;
        };
        for (cid, cs) in chain.into_iter().rev() {
            let apply = Box::pin(crate::tree_ops::apply_changes(repo, base, &cs.changes));
            base = match scope {
                RootScope::Under(a) => Repo::under(&[a], apply).await?,
                RootScope::Stored => Repo::under_no_changeset(apply).await?,
            };
            memo.insert(cid, (base, scope));
            stats.roots_computed += 1;
        }
        out.push((base, scope));
    }
    Ok(out)
}

/// A `root_tree` row that does not decode is not trusted: the mark
/// computes that root instead, and says so once per row.
fn undecodable_root_row(stats: &mut MarkStats, id: &ChangesetId, e: &Error) {
    stats.root_rows_undecodable += 1;
    tracing::warn!(
        changeset = %id,
        error = %e,
        "a root_tree row does not decode; the mark computes the root instead \
         (`leep-server verify` reports such rows)"
    );
}

/// Root trees a full mark keeps besides those of stored changesets.
async fn backup_roots(repo: &Repo, opts: &GcOptions, started_at: i64) -> Result<Vec<Hash>> {
    // Both marks: an incremental one trusts its rows, but the trees of a
    // changeset no blob GC ever marked have none.
    match opts.backup_fence {
        Some(f) => {
            crate::changeset_sweep::tombstoned_roots(repo, started_at.saturating_sub(secs(f))).await
        }
        None => Ok(Vec::new()),
    }
}

/// What a full mark walks: every node and content it keeps.
#[cfg(test)]
pub(crate) async fn full_mark_walked(r: &Repo) -> Result<HashSet<Hash>> {
    let mut stats = MarkStats::default();
    Ok(mark(r, Mark::Full, false, &mut stats, &[], &None)
        .await?
        .walked)
}

/// Test oracle: an incremental mark that records what it walks must agree
/// with a full mark on every stored blob and every referenced object, and
/// every row it trusts must name a referenced object or a stored changeset.
/// Returns how many changesets the incremental mark walked.
#[cfg(test)]
pub(crate) async fn check_incremental_mark(r: &Repo) -> std::result::Result<u64, String> {
    let mut stats = MarkStats::default();
    let full = mark(r, Mark::Full, false, &mut stats, &[], &None)
        .await
        .map_err(|e| e.to_string())?
        .walked;
    let mut stats = MarkStats::default();
    let inc = mark(r, Mark::Incremental, true, &mut stats, &[], &None)
        .await
        .map_err(|e| e.to_string())?;
    let mut all: Vec<Hash> = r
        .blobs()
        .list_page(None, usize::MAX)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|m| m.hash)
        .collect();
    all.extend(full.iter().copied());
    all.sort_unstable();
    all.dedup();
    let (got, _) = inc.which(r, &all).await.map_err(|e| e.to_string())?;
    for (h, g) in all.iter().zip(got) {
        if g != full.contains(h) {
            return Err(format!("{h} is marked {g} incrementally, {} fully", !g));
        }
    }
    let ids: HashSet<Hash> = r
        .meta()
        .list_changesets(None, usize::MAX)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|id| id.0)
        .collect();
    let rows = r
        .meta()
        .list_derived(GC_MARK, None, usize::MAX)
        .await
        .map_err(|e| e.to_string())?;
    // A wrong value is a damaged mark, still a mark (see `is_mark`).
    for (key, _) in rows {
        if !(full.contains(&key) || ids.contains(&key)) {
            return Err(format!("row {key} names nothing referenced"));
        }
    }
    // Every mark in a segment the next run would trust names a referenced
    // object or a stored changeset.
    let next = MarkRecord::load(r, true, false)
        .await
        .map_err(|e| e.to_string())?;
    for key in next.all_hashes() {
        if !(full.contains(key) || ids.contains(key)) {
            return Err(format!("segment mark {key} names nothing referenced"));
        }
    }
    Ok(stats.changesets_walked)
}

/// Test oracle for ADR 0103's invariant: every prefix of the manifest's
/// live list that a reader would trust (plus the `gc-mark-v1` rows while
/// they count) is closed. For each prefix, everything directly below a
/// marked changeset or tree node (its `Modify` contents and root tree, or
/// its entries) is marked within that prefix or by a row. Checked one
/// segment at a time: the marks of segment `i` must have their children in
/// segments `0..=i`. Objects no stored changeset references (a deleted
/// changeset's mark) have nothing to check.
#[cfg(test)]
pub(crate) async fn check_mark_closure(r: &Repo) -> std::result::Result<(), String> {
    use crate::gc_segments::{decode_segment, read_manifest, Manifest, ManifestRead};
    let err = |e: Error| e.to_string();
    let m = match read_manifest(r).await.map_err(err)? {
        ManifestRead::Absent => Manifest::default(),
        ManifestRead::Read(m) => m,
        // Trusted by no reader.
        ManifestRead::Damaged => return Ok(()),
    };
    // What is directly below each referenced changeset and tree node.
    let mut below: std::collections::HashMap<Hash, Vec<Hash>> = Default::default();
    let ids = r
        .meta()
        .list_changesets(None, usize::MAX)
        .await
        .map_err(err)?;
    let changesets = r.meta().get_changesets(&ids).await.map_err(err)?;
    let roots = r.root_trees(&ids).await.map_err(err)?;
    let mut stack = Vec::new();
    for ((id, cs), root) in ids.iter().zip(changesets).zip(roots) {
        let Some(cs) = cs else { continue };
        let mut v: Vec<Hash> = cs
            .changes
            .values()
            .filter_map(|c| match c {
                FileChange::Modify { content, .. } => Some(*content),
                _ => None,
            })
            .collect();
        v.push(root);
        below.insert(id.0, v);
        stack.push(root);
    }
    while let Some(t) = stack.pop() {
        if below.contains_key(&t) {
            continue;
        }
        let node = r.read_tree(t).await.map_err(err)?;
        let mut v = Vec::new();
        for e in node.entries.values() {
            match e {
                TreeEntry::File { content, .. } => v.push(*content),
                TreeEntry::Dir { tree } => {
                    v.push(*tree);
                    stack.push(*tree);
                }
            }
        }
        below.insert(t, v);
    }
    let mut marked: HashSet<Hash> = HashSet::new();
    if !m.rows_retired {
        let rows = r
            .meta()
            .list_derived(GC_MARK, None, usize::MAX)
            .await
            .map_err(err)?;
        marked.extend(rows.into_iter().map(|(k, _)| k));
    }
    for (i, s) in m.live.iter().enumerate() {
        // A reader trusts no further than the first segment it cannot read.
        let Ok(Some(data)) = r.blobs().get(&s.hash).await else {
            break;
        };
        let Ok(hashes) = decode_segment(&s.hash, &data) else {
            break;
        };
        marked.extend(hashes.iter().copied());
        for h in &hashes {
            for child in below.get(h).into_iter().flatten() {
                if !marked.contains(child) {
                    return Err(format!(
                        "the first {} of {} live segments are not closed: {h} is marked \
                         but {child} below it is not (rows counted: {})",
                        i + 1,
                        m.live.len(),
                        !m.rows_retired
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Mark `root` and everything below it that is not marked yet, emitting
/// marks in post-order: a node's mark follows its entries' marks. Iterative, with an
/// explicit stack. A node joins `walked` when it is expanded, so a node in
/// `walked` but not yet written is on the current path, which content
/// addressing makes impossible below itself.
/// With `skip_missing`, a node that is not found is left out, counted there,
/// and the walk goes on with the rest of the stack, its siblings included. It stays in
/// `walked` unwritten without being on the path: only the extra roots'
/// walks skip, and they run last with writes off.
async fn walk_tree(
    repo: &Repo,
    root: Hash,
    trust: bool,
    check: bool,
    mut skip_missing: Option<&mut u64>,
    walked: &mut HashSet<Hash>,
    out: &mut MarkWriter<'_>,
) -> Result<()> {
    let mut stack: Vec<(Hash, bool)> = vec![(root, false)];
    while let Some((tree, expanded)) = stack.pop() {
        if expanded {
            out.push(tree).await?;
            continue;
        }
        // Tree and blob hashes are domain-separated, so one set serves both.
        if !walked.insert(tree) {
            continue;
        }
        stack.push((tree, true));
        let entries = match repo.read_tree(tree).await {
            Ok(node) => node.entries,
            Err(Error::NotFound(_)) if skip_missing.is_some() => {
                if let Some(n) = skip_missing.as_deref_mut() {
                    *n += 1;
                }
                stack.pop();
                continue;
            }
            Err(e) => return Err(e),
        };
        let fresh: Vec<Hash> = entries
            .values()
            .map(|e| match e {
                TreeEntry::File { content, .. } => *content,
                TreeEntry::Dir { tree } => *tree,
            })
            .filter(|h| !walked.contains(h))
            .collect();
        let known = if trust {
            out.known(check, &fresh).await?
        } else {
            HashSet::new()
        };
        for entry in entries.into_values() {
            match entry {
                TreeEntry::File { content, .. } => {
                    if !known.contains(&content) && walked.insert(content) {
                        out.push(content).await?;
                    }
                }
                TreeEntry::Dir { tree } => {
                    if !known.contains(&tree) && !walked.contains(&tree) {
                        stack.push((tree, false));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Phase one: mark, then write a condemnation for every unreferenced blob
/// that is old and unclaimed. Deletes nothing. Marks incrementally.
pub async fn condemn(repo: &Repo, opts: &GcOptions, clock: &dyn Clock) -> Result<CondemnReport> {
    condemn_with(repo, opts, Mark::Incremental, clock).await
}

/// [`condemn`] with a choice of mark.
pub async fn condemn_with(
    repo: &Repo,
    opts: &GcOptions,
    mode: Mark,
    clock: &dyn Clock,
) -> Result<CondemnReport> {
    let lease = if opts.dry_run {
        None
    } else {
        crate::gc_lease::GcLease::acquire(repo.meta(), "blob-condemn").await?
    };
    let work = condemn_leased(repo, opts, mode, clock, &lease);
    let result = crate::gc_lease::while_held(&lease, work).await;
    crate::gc_lease::release(lease, result).await
}

async fn condemn_leased(
    repo: &Repo,
    opts: &GcOptions,
    mode: Mark,
    clock: &dyn Clock,
    lease: &Option<crate::gc_lease::GcLease>,
) -> Result<CondemnReport> {
    let mut report = CondemnReport::default();
    let started_at = clock.now();
    let mut stats = MarkStats::default();
    let extra = backup_roots(repo, opts, started_at).await?;
    let mut marked = mark(repo, mode, !opts.dry_run, &mut stats, &extra, lease).await?;
    report.changesets_scanned = stats.changesets_scanned;
    report.changesets_walked = stats.changesets_walked;
    report.kept_tree_nodes_missing = stats.kept_tree_nodes_missing;
    report.roots_computed = stats.roots_computed;
    report.marked = marked.walked.len() as u64;
    report.mark_segments = marked.record.live_count();
    // Live segments are the record itself; retired ones are collected like
    // orphans but reported apart (ADR 0103).
    let live = marked.record.live();
    let retired = marked.record.retired();
    let mut retired_stored: HashSet<Hash> = HashSet::new();
    // Derived segments likewise (ADR 0104): live ones are never condemned,
    // retired ones are collected like orphans and reported apart.
    let derived = crate::derived_segments::gc_view(repo).await?;
    report.derived_segments = derived.segments;
    report.damaged_derived_manifests = derived.damaged.clone();
    marked.record.recheck(repo).await?;
    let grace = secs(opts.grace);
    let cutoff = started_at.saturating_sub(grace);
    let mut after: Option<Hash> = None;
    loop {
        let page = repo.blobs().list_page(after, PAGE).await?;
        let Some(last) = page.last().map(|m| m.hash) else {
            break;
        };
        after = Some(last);
        let hashes: Vec<Hash> = page.iter().map(|b| b.hash).collect();
        let (referenced, earlier) = marked.which(repo, &hashes).await?;
        report.marked_earlier += earlier;
        for (blob, referenced) in page.into_iter().zip(referenced) {
            if live.contains(&blob.hash) || derived.live.contains(&blob.hash) {
                continue;
            }
            let derived_segment = derived.retired.contains(&blob.hash);
            let segment = retired.contains(&blob.hash) || derived_segment;
            if retired.contains(&blob.hash) {
                retired_stored.insert(blob.hash);
            }
            if !segment {
                report.blobs_scanned += 1;
            }
            if referenced {
                continue;
            }
            match blob.modified {
                Some(t) if t > cutoff => {
                    report.kept_by_grace += u64::from(!segment);
                    continue;
                }
                None if grace > 0 => {
                    report.kept_unknown_mtime += u64::from(!segment);
                    continue;
                }
                _ => {}
            }
            if repo.claimed_since(&blob.hash, cutoff).await? {
                report.kept_by_claim += u64::from(!segment);
                continue;
            }
            let state = repo.fence_state(&blob.hash).await?;
            if state.is_condemned() {
                report.already_condemned += u64::from(!segment);
                continue;
            }
            // Rescued from a delete nobody settled: the upload still waits on
            // it, and a new condemnation would end that wait while the delete
            // may be in flight. The next collect settles it.
            if state.doom_state() == Some(Doom::Deleting) {
                report.kept_by_claim += u64::from(!segment);
                continue;
            }
            if derived.keeps_unknown(repo, &blob.hash).await? {
                report.kept_derived_unknown += 1;
                continue;
            }
            if !opts.dry_run {
                crate::gc_lease::check(lease)?;
                // Strictly after any earlier condemnation, hence after any
                // rescue of it, even if the clock stepped back.
                let at = state.condemned.map_or(0, |c| c + 1).max(clock.now());
                repo.meta()
                    .put_derived(BLOB_CONDEMNED, &blob.hash, time_value(at))
                    .await?;
            }
            if derived_segment {
                report.derived_segments_condemned += 1;
            } else if segment {
                report.segments_condemned += 1;
            } else {
                report.condemned += 1;
                report.condemned_bytes += blob.size;
            }
        }
    }
    // The listing saw every stored blob: a retired segment it did not see
    // is gone and need not be remembered.
    marked
        .record
        .prune_retired(repo, lease, |h| retired_stored.contains(h))
        .await?;
    if !opts.dry_run {
        let before = cutoff.saturating_sub(secs(opts.fence));
        report.claims_pruned = prune_claims(repo, lease, before).await?;
    }
    Ok(report)
}

/// Delete the [`BLOB_CLAIM`] rows written before `before`: this condemn's
/// cutoff less the fence. Every upload and every "present" answer writes a
/// claim, so without this they grow with every blob ever stored.
///
/// A claim only keeps `condemn` from picking its blob, and only while it is
/// at or after `started_at - grace`, so one older than this run's cutoff
/// already protects nothing here, nor in a later run whose clock reads no
/// more than the fence earlier. Claims are outside GC's safety argument
/// (ADR 0012): one pruned too early, by a run with a shorter grace than
/// the next or on a clock that steps back further than the fence, can let
/// a later run condemn a blob a client was told exists. The client then
/// hears "missing blob" and uploads it again; nothing a changeset
/// references is ever lost.
///
/// Each delete is conditional on the value read: a claim an upload or a
/// dedup check rewrites between the listing and the delete carries a newer
/// time and stays (one statement on the SQL stores). A rewrite to the same
/// bytes would come from a server clock more than a grace behind, whose
/// claim was already expired. Rows that do not decode are left for
/// `verify` to report; `condemn` treats them as protecting. Condemn holds
/// the `gc` lease, so no other run prunes or condemns meanwhile, and a
/// crash part way leaves only claims a later run prunes.
async fn prune_claims(
    repo: &Repo,
    lease: &Option<crate::gc_lease::GcLease>,
    before: i64,
) -> Result<u64> {
    let mut pruned = 0;
    let mut after = None;
    loop {
        let page = repo
            .meta()
            .list_derived(BLOB_CLAIM, after, PRUNE_PAGE)
            .await?;
        let Some((last, _)) = page.last() else {
            break;
        };
        after = Some(*last);
        let short = page.len() < PRUNE_PAGE;
        let expired: Vec<(Hash, Bytes)> = page
            .into_iter()
            .filter(|(_, v)| {
                <[u8; 8]>::try_from(v.as_ref()).is_ok_and(|b| i64::from_be_bytes(b) < before)
            })
            .collect();
        if !expired.is_empty() {
            crate::gc_lease::check(lease)?;
            pruned += repo
                .meta()
                .delete_derived_values(BLOB_CLAIM, &expired)
                .await?;
        }
        if short {
            break;
        }
    }
    Ok(pruned)
}

/// Phase two: delete blobs whose condemnation is at least `fence` older than
/// this run's start and that nothing has rescued. The mark runs after the
/// fence, so it sees every changeset stored by a request that passed its
/// check before the condemnation. Marks incrementally.
pub async fn collect(repo: &Repo, opts: &GcOptions, clock: &dyn Clock) -> Result<CollectReport> {
    collect_with(repo, opts, Mark::Incremental, clock).await
}

/// [`collect`] with a choice of mark.
pub async fn collect_with(
    repo: &Repo,
    opts: &GcOptions,
    mode: Mark,
    clock: &dyn Clock,
) -> Result<CollectReport> {
    check_fence(opts)?;
    let lease = if opts.dry_run {
        None
    } else {
        crate::gc_lease::GcLease::acquire(repo.meta(), "blob-collect").await?
    };
    let work = collect_leased(repo, opts, mode, clock, &lease);
    let result = crate::gc_lease::while_held(&lease, work).await;
    crate::gc_lease::release(lease, result).await
}

async fn collect_leased(
    repo: &Repo,
    opts: &GcOptions,
    mode: Mark,
    clock: &dyn Clock,
    lease: &Option<crate::gc_lease::GcLease>,
) -> Result<CollectReport> {
    let mut report = CollectReport::default();
    let started_at = clock.now();
    let eligible_before = started_at.saturating_sub(secs(opts.fence));
    let mut stats = MarkStats::default();
    let mut leftovers = crate::gc_lease::Leftovers::new(opts.fence);
    let extra = backup_roots(repo, opts, started_at).await?;
    let mut marked = mark(repo, mode, !opts.dry_run, &mut stats, &extra, lease).await?;
    report.changesets_scanned = stats.changesets_scanned;
    report.changesets_walked = stats.changesets_walked;
    report.kept_tree_nodes_missing = stats.kept_tree_nodes_missing;
    report.roots_computed = stats.roots_computed;
    report.marked = marked.walked.len() as u64;
    // Mark segments are tallied apart: a live one counts as referenced, a
    // retired one is collected like an orphan (ADR 0103).
    let live = marked.record.live();
    let retired = marked.record.retired();
    let mut retired_stored: HashSet<Hash> = HashSet::new();
    let mut seg = CollectReport::default();
    // Derived segments (ADR 0104), read now, after the fence: a live one
    // an earlier condemn saw as an orphan is rescued here.
    let derived = crate::derived_segments::gc_view(repo).await?;
    let mut dseg = CollectReport::default();
    let mut kept_unknown = 0u64;
    let mut deleted_now: HashSet<Hash> = HashSet::new();
    // What the mark trusted must still be the record before anything is
    // deleted; `which` checks again after each row read.
    marked.record.recheck(repo).await?;
    let mut after: Option<Hash> = None;
    loop {
        let page = repo.blobs().list_page(after, PAGE).await?;
        let Some(last) = page.last().map(|m| m.hash) else {
            break;
        };
        after = Some(last);
        // Condemnation rows for the whole page in one read; only blobs that
        // have one need the rest of their fence state.
        let hashes: Vec<Hash> = page.iter().map(|b| b.hash).collect();
        let rows = repo
            .meta()
            .get_derived_many(BLOB_CONDEMNED, &hashes)
            .await?;
        let mut candidates = Vec::new();
        for (blob, row) in page.into_iter().zip(rows) {
            let derived_segment =
                derived.live.contains(&blob.hash) || derived.retired.contains(&blob.hash);
            let segment = live.contains(&blob.hash) || retired.contains(&blob.hash);
            if retired.contains(&blob.hash) {
                retired_stored.insert(blob.hash);
            }
            let report = if derived_segment {
                &mut dseg
            } else if segment {
                &mut seg
            } else {
                &mut report
            };
            report.blobs_scanned += 1;
            if row.is_none() {
                continue;
            }
            let mut state = repo.fence_state(&blob.hash).await?;
            if state.doom_state() == Some(Doom::Deleting) && !opts.dry_run {
                leftovers.wait(clock).await;
                state = repo.fence_state(&blob.hash).await?;
            }
            let Some(c) = state.condemned else {
                continue;
            };
            if c > eligible_before {
                report.fence_pending += 1;
                continue;
            }
            candidates.push((blob, state, c, segment, derived_segment));
        }
        let hashes: Vec<Hash> = candidates.iter().map(|(b, _, _, _, _)| b.hash).collect();
        let (referenced, _) = marked.which(repo, &hashes).await?;
        for ((blob, state, c, segment, derived_segment), is_marked) in
            candidates.into_iter().zip(referenced)
        {
            // A live segment is referenced: an older `gc` that does not know
            // segments may have condemned it.
            let is_marked =
                is_marked || live.contains(&blob.hash) || derived.live.contains(&blob.hash);
            let report = if derived_segment {
                &mut dseg
            } else if segment {
                &mut seg
            } else {
                &mut report
            };
            report.condemned += 1;
            if !state.is_condemned() {
                if !is_marked {
                    report.rescued_by_claim += 1;
                }
                if !opts.dry_run {
                    repo.settle_doom(&blob.hash, &state, &mut deleted_now)
                        .await?;
                }
                continue;
            }
            let is_marked = is_marked || {
                let keep = derived.keeps_unknown(repo, &blob.hash).await?;
                kept_unknown += u64::from(keep);
                keep
            };
            if is_marked {
                // Stored by a request that checked before the condemnation.
                // Clearing the condemnation lets clients reuse the blob.
                if !opts.dry_run {
                    repo.meta()
                        .put_derived(BLOB_RESCUE, &blob.hash, time_value(c))
                        .await?;
                    repo.settle_doom(&blob.hash, &state, &mut deleted_now)
                        .await?;
                }
                report.rescued_by_reference += 1;
                continue;
            }
            if blob.modified.is_some_and(|t| t > c) {
                report.rescued_by_upload += 1;
                if !opts.dry_run {
                    repo.settle_doom(&blob.hash, &state, &mut deleted_now)
                        .await?;
                }
                continue;
            }
            if opts.dry_run {
                report.deleted += 1;
                report.deleted_bytes += blob.size;
                continue;
            }
            crate::gc_lease::check(lease)?;
            // Handshake: announce the delete, then look for a rescue. An
            // upload writes its rescue and then looks for the announcement.
            repo.meta()
                .put_derived(BLOB_DOOM, &blob.hash, doom_value(c, Doom::Deleting))
                .await?;
            let now = repo.fence_state(&blob.hash).await?;
            if now.condemned != Some(c) || !now.is_condemned() {
                repo.meta()
                    .put_derived(BLOB_DOOM, &blob.hash, doom_value(c, Doom::Abandoned))
                    .await?;
                report.rescued_by_claim += 1;
                continue;
            }
            repo.blobs().delete(&blob.hash).await?;
            repo.meta()
                .put_derived(BLOB_DOOM, &blob.hash, doom_value(c, Doom::Deleted))
                .await?;
            report.deleted += 1;
            report.deleted_bytes += blob.size;
            deleted_now.insert(blob.hash);
            if segment {
                retired_stored.remove(&blob.hash);
            }
        }
    }
    report.segments_deleted = seg.deleted;
    report.mark_segments = marked.record.live_count();
    report.derived_segments = derived.segments;
    report.derived_segments_deleted = dseg.deleted;
    report.kept_derived_unknown = kept_unknown;
    if !opts.dry_run {
        marked
            .record
            .prune_retired(repo, lease, |h| retired_stored.contains(h))
            .await?;
        report.finished_from_earlier =
            finish_earlier_deletes(repo, lease, clock, &mut leftovers, &mut deleted_now).await?;
        report.fence_rows_pruned = prune_fence_rows(repo, lease, started_at, &deleted_now).await?;
    }
    Ok(report)
}

/// Settle every delete still announced: those of blobs an earlier collect
/// deleted, or had sent the delete of, before it died. The listing does not
/// show them, so nothing above revisits them, and uploads of their bytes
/// would be refused for good until one left a copy for a later run to list.
/// Returns how many.
///
/// After this run's own deletes, which are all settled, and after
/// [`Leftovers::wait`](crate::gc_lease::Leftovers::wait).
async fn finish_earlier_deletes(
    repo: &Repo,
    lease: &Option<crate::gc_lease::GcLease>,
    clock: &dyn Clock,
    leftovers: &mut crate::gc_lease::Leftovers,
    deleted: &mut HashSet<Hash>,
) -> Result<u64> {
    let mut finished = 0;
    let mut after = None;
    loop {
        let page = repo
            .meta()
            .list_derived(BLOB_DOOM, after, PRUNE_PAGE)
            .await?;
        let Some((last, _)) = page.last() else {
            break;
        };
        after = Some(*last);
        let short = page.len() < PRUNE_PAGE;
        for (hash, v) in &page {
            // A row that does not decode is left for `verify` to report.
            if !matches!(decode_doom(v), Ok((_, Doom::Deleting))) {
                continue;
            }
            // One that answers an older condemnation refuses nobody, and
            // would cost every collect a fence.
            if repo.fence_state(hash).await?.doom_state() != Some(Doom::Deleting) {
                continue;
            }
            leftovers.wait(clock).await;
            let state = repo.fence_state(hash).await?;
            // Stored and condemned still: the next collect deletes it.
            if state.is_condemned() && repo.blobs().contains(hash).await? {
                continue;
            }
            crate::gc_lease::check(lease)?;
            finished += u64::from(state.doom_state() == Some(Doom::Deleting));
            repo.settle_doom(hash, &state, deleted).await?;
        }
        if short {
            break;
        }
    }
    Ok(finished)
}

/// How long the fence rows of a deleted blob stay after a collect first saw
/// it deleted. Long past any fence, upload or backup in flight: an upload of
/// the same bytes afterwards finds no condemnation and stores them as new.
pub const FENCE_ROW_RETENTION: Duration = Duration::from_secs(30 * 86_400);

/// A [`BLOB_DOOM_SEEN`] value. Public only for the fuzz harness.
#[doc(hidden)]
pub fn seen_value(epoch: i64, at: i64) -> Bytes {
    let mut v = epoch.to_be_bytes().to_vec();
    v.extend_from_slice(&at.to_be_bytes());
    Bytes::from(v)
}

/// A [`BLOB_DOOM_SEEN`] value's condemnation time and when it was seen.
/// Public only for the fuzz harness.
#[doc(hidden)]
pub fn decode_seen(v: &[u8]) -> Option<(i64, i64)> {
    let (e, t) = v.split_at_checked(8)?;
    Some((
        i64::from_be_bytes(e.try_into().ok()?),
        i64::from_be_bytes(t.try_into().ok()?),
    ))
}

/// Delete the fence rows (condemnation, rescue, doom, and the seen row) of
/// blobs whose doom says `deleted` for their current condemnation (a blob
/// rescued from a dead run's delete may still be stored), once a collect first saw that doom at least
/// [`FENCE_ROW_RETENTION`] before `now`. A doom seen for the first time is
/// only recorded as seen at `now`; a blob this run deleted, or settled a
/// dead run's delete of (`deleted_now`), is never pruned. Counting from the
/// condemnation instead would prune the rows of a blob condemned long ago
/// seconds after its delete, while an upload racing the delete still needs
/// the condemnation to write the blob again. Every blob ever deleted left
/// at least two rows for good; segment churn (ADR 0103, 0104) makes that
/// steady. The condemnation goes first, so a reader in between finds no
/// condemnation, which is what it finds after. Collect holds the `gc`
/// lease, so no condemn writes a new condemnation meanwhile; a rescue an
/// upload writes meanwhile may stay behind, inert without its condemnation.
async fn prune_fence_rows(
    repo: &Repo,
    lease: &Option<crate::gc_lease::GcLease>,
    now: i64,
    deleted_now: &HashSet<Hash>,
) -> Result<u64> {
    let before = now.saturating_sub(secs(FENCE_ROW_RETENTION));
    // A blob deleted again (stored again without its condemnation being
    // answered, then collected for the same condemnation) starts a new
    // sighting: a seen row from its earlier delete must not count.
    let again: Vec<Hash> = deleted_now.iter().copied().collect();
    for chunk in again.chunks(PRUNE_PAGE) {
        crate::gc_lease::check(lease)?;
        repo.meta()
            .delete_derived_keys(&[BLOB_DOOM_SEEN], chunk)
            .await?;
    }
    let mut pruned = 0;
    let mut after = None;
    loop {
        let page = repo
            .meta()
            .list_derived(BLOB_DOOM, after, PRUNE_PAGE)
            .await?;
        let Some((last, _)) = page.last() else {
            break;
        };
        after = Some(*last);
        let short = page.len() < PRUNE_PAGE;
        let deleted: Vec<(Hash, i64)> = page
            .iter()
            .filter(|(h, _)| !deleted_now.contains(h))
            .filter_map(|(h, v)| match decode_doom(v) {
                Ok((epoch, Doom::Deleted)) => Some((*h, epoch)),
                _ => None,
            })
            .collect();
        if !deleted.is_empty() {
            let keys: Vec<Hash> = deleted.iter().map(|(h, _)| *h).collect();
            let condemned = repo.meta().get_derived_many(BLOB_CONDEMNED, &keys).await?;
            let seen = repo.meta().get_derived_many(BLOB_DOOM_SEEN, &keys).await?;
            let mut done = Vec::new();
            let mut first_seen = Vec::new();
            for (((h, epoch), c), seen) in deleted.iter().zip(condemned).zip(seen) {
                // Only where the doom answers the condemnation that stands: a
                // later one (the blob uploaded and orphaned again) is live.
                let current = c
                    .as_ref()
                    .is_none_or(|v| decode_time(BLOB_CONDEMNED, v).ok() == Some(*epoch));
                if !current {
                    continue;
                }
                match seen.as_deref().and_then(decode_seen) {
                    Some((e, at)) if e == *epoch => {
                        if at <= before {
                            done.push(*h);
                        }
                    }
                    // Not seen yet for this condemnation: from now on.
                    _ => first_seen.push(DerivedRow::new(
                        BLOB_DOOM_SEEN,
                        *h,
                        seen_value(*epoch, now),
                    )),
                }
            }
            if !first_seen.is_empty() {
                crate::gc_lease::check(lease)?;
                repo.meta().put_derived_many(&first_seen).await?;
            }
            if !done.is_empty() {
                crate::gc_lease::check(lease)?;
                repo.meta()
                    .delete_derived_keys(&[BLOB_CONDEMNED], &done)
                    .await?;
                // One statement on the SQL stores, so a seen row never
                // outlives its doom there. A crash between the two calls
                // leaves rescue, doom and seen rows without a condemnation:
                // the next collect finds the doom answering no standing
                // condemnation and its seen row old, and finishes.
                repo.meta()
                    .delete_derived_keys(&[BLOB_RESCUE, BLOB_DOOM, BLOB_DOOM_SEEN], &done)
                    .await?;
                pruned += done.len() as u64;
            }
        }
        if short {
            break;
        }
    }
    Ok(pruned)
}

/// Doom and claim rows read per page while pruning.
const PRUNE_PAGE: usize = 500;

/// Parse `0`, `90s`, `30m`, `24h` or `7d`. A bare number is seconds.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    let bad = || Error::Invalid(format!("bad duration {s:?}; use e.g. 0, 90s, 30m, 24h, 7d"));
    let (num, unit) = match s.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => s.split_at(i),
        None => (s, "s"),
    };
    let n: u64 = num.parse().map_err(|_| bad())?;
    let mult = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return Err(bad()),
    };
    n.checked_mul(mult).map(Duration::from_secs).ok_or_else(bad)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use bytes::Bytes;
    use leep_core::api::{Authorship, MergeRequest, MergeResponse};
    use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
    use leep_core::{BlobMeta, BlobStore, Changeset, FileKind, MetaStore, RepoPath, TreeNode};

    use super::*;

    const HOUR: i64 = 3600;

    fn now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn setup() -> (Repo, Arc<MemoryBlobStore>) {
        let blobs = Arc::new(MemoryBlobStore::new());
        let repo = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new()));
        (repo, blobs)
    }

    /// The walk of a deleted changeset's tree, kept until the backup fence
    /// passes, skips a node that is gone and marks the rest of the tree:
    /// the gone node's sibling, and what is below it.
    #[tokio::test]
    async fn a_kept_tree_with_a_node_gone_still_marks_its_siblings() {
        let blobs = Arc::new(MemoryBlobStore::new());
        let meta = Arc::new(MemoryMetaStore::new());
        let r = Repo::new(blobs.clone(), meta.clone()).with_lazy_create_trees(false);
        let c = commit(
            &r,
            &[],
            &[("x/a.txt", Some("kept a\n")), ("y/b.txt", Some("lost b\n"))],
        )
        .await;
        let root = r.root_tree(c).await.unwrap();
        let node = r.read_tree(root).await.unwrap();
        let dir = |name: &str| match node.entries.get(name) {
            Some(TreeEntry::Dir { tree }) => *tree,
            other => panic!("{name}: {other:?}"),
        };
        let (x, y) = (dir("x"), dir("y"));
        assert!(meta.remove_changeset(&c));
        // The stack takes the last entry first, so `y` is read before `x`:
        // its NotFound used to end the walk with `x` unmarked.
        blobs.delete(&y).await.unwrap();
        let fresh = Repo::new(blobs.clone(), meta.clone());
        let mut stats = MarkStats::default();
        let walked = mark(&fresh, Mark::Full, false, &mut stats, &[root], &None)
            .await
            .unwrap()
            .walked;
        assert_eq!(stats.kept_tree_nodes_missing, 1, "the gone node, counted");
        let a = Hash::of_blob(b"kept a\n");
        assert!(walked.contains(&root), "the kept root");
        assert!(walked.contains(&x), "the gone node's sibling");
        assert!(walked.contains(&a), "the file below the sibling");
        assert!(!walked.contains(&Hash::of_blob(b"lost b\n")));
    }

    /// A stored changeset's tree must be walked whole: a node of it that is
    /// neither stored nor derivable (its parent's changeset is gone) fails
    /// the mark rather than being skipped, as the kept trees' nodes are.
    #[tokio::test]
    async fn a_live_tree_with_a_node_gone_fails_the_mark() {
        let blobs = Arc::new(MemoryBlobStore::new());
        let meta = Arc::new(MemoryMetaStore::new());
        let r = Repo::new(blobs.clone(), meta.clone()).with_lazy_create_trees(false);
        let c1 = commit(
            &r,
            &[],
            &[("x/a.txt", Some("a1\n")), ("y/b.txt", Some("b\n"))],
        )
        .await;
        let c2 = commit(&r, &[c1], &[("x/a.txt", Some("a2\n"))]).await;
        let root = r.root_tree(c2).await.unwrap();
        let y = match r.read_tree(root).await.unwrap().entries.get("y") {
            Some(TreeEntry::Dir { tree }) => *tree,
            other => panic!("y: {other:?}"),
        };
        // `y` is unchanged in c2: deriving it needs c1's tree.
        assert!(meta.remove_changeset(&c1));
        blobs.delete(&y).await.unwrap();
        let fresh = Repo::new(blobs.clone(), meta.clone());
        let mut stats = MarkStats::default();
        let Err(e) = mark(&fresh, Mark::Full, false, &mut stats, &[], &None).await else {
            panic!("a mark that could not read a live node succeeded");
        };
        assert!(matches!(e, Error::NotFound(_)), "{e}");
    }

    /// The kept trees of deleted changesets are walked after the record is
    /// finished, and are not in it: an incremental run must not trust them.
    #[tokio::test]
    async fn kept_trees_are_walked_but_not_recorded() {
        let blobs = Arc::new(MemoryBlobStore::new());
        let meta = Arc::new(MemoryMetaStore::new());
        let r = Repo::new(blobs.clone(), meta.clone()).with_lazy_create_trees(false);
        let live = commit(&r, &[], &[("k/a.txt", Some("live a\n"))]).await;
        // More nodes than a test build's checkpoint, so a walk that
        // recorded would publish some of them.
        let names: Vec<(String, String)> = (0..10)
            .map(|i| (format!("z/b{i}.txt"), format!("kept b{i}\n")))
            .collect();
        let files: Vec<(&str, Option<&str>)> = names
            .iter()
            .map(|(p, t)| (p.as_str(), Some(t.as_str())))
            .collect();
        let gone = commit(&r, &[], &files).await;
        let (live_root, kept_root) = (
            r.root_tree(live).await.unwrap(),
            r.root_tree(gone).await.unwrap(),
        );
        assert!(meta.remove_changeset(&gone));
        let fresh = Repo::new(blobs.clone(), meta.clone());
        let mut stats = MarkStats::default();
        let marked = mark(&fresh, Mark::Full, true, &mut stats, &[kept_root], &None)
            .await
            .unwrap();
        let kept = names.iter().map(|(_, t)| Hash::of_blob(t.as_bytes()));
        for h in std::iter::once(kept_root).chain(kept) {
            assert!(marked.walked.contains(&h), "{h}");
            assert!(!marked.record.contains(&h), "{h} recorded");
        }
        assert!(
            marked.record.contains(&live_root),
            "the live tree is recorded"
        );
        assert!(marked.record.contains(&Hash::of_blob(b"live a\n")));
    }

    /// One GC at a time (ADR 0059 section 6): blob condemn and collect
    /// refuse while a changeset collect holds the gc lease, and run once it
    /// is released. A dry run takes no lease.
    #[tokio::test]
    async fn blob_gc_refuses_during_changeset_collect() {
        let (repo, _) = setup();
        let held = crate::gc_lease::GcLease::acquire(repo.meta(), "changeset-collect")
            .await
            .unwrap()
            .unwrap();
        let opts = GcOptions::default();
        let clock = TestClock::at(now());
        for e in [
            collect(&repo, &opts, &clock).await.unwrap_err(),
            condemn(&repo, &opts, &clock).await.unwrap_err(),
        ] {
            assert!(matches!(e, Error::Conflict(_)), "{e}");
            assert!(e.to_string().contains("changeset-collect"), "{e}");
        }
        let dry = GcOptions {
            dry_run: true,
            ..GcOptions::default()
        };
        condemn(&repo, &dry, &clock).await.unwrap();
        held.release().await.unwrap();
        collect(&repo, &opts, &clock).await.unwrap();
        condemn(&repo, &opts, &clock).await.unwrap();
    }

    /// A clock that only moves when told to or when GC sleeps.
    struct TestClock(Mutex<i64>);

    impl TestClock {
        fn at(t: i64) -> Self {
            TestClock(Mutex::new(t))
        }

        fn advance(&self, secs: i64) {
            *self.0.lock().unwrap() += secs;
        }
    }

    #[async_trait]
    impl Clock for TestClock {
        fn now(&self) -> i64 {
            *self.0.lock().unwrap()
        }

        async fn sleep(&self, d: Duration) {
            self.advance(d.as_secs() as i64);
        }
    }

    const FENCE: i64 = 600;

    fn opts(grace_hours: u64, dry_run: bool) -> GcOptions {
        GcOptions {
            grace: Duration::from_secs(grace_hours * 3600),
            fence: Duration::from_secs(FENCE as u64),
            unsafe_no_fence: false,
            dry_run,
            backup_fence: None,
        }
    }

    /// Condemn, wait out the fence and collect, starting now.
    async fn gc(r: &Repo, grace_hours: u64, dry_run: bool) -> GcReport {
        gc_at(r, grace_hours, dry_run, now()).await
    }

    async fn gc_at(r: &Repo, grace_hours: u64, dry_run: bool, at: i64) -> GcReport {
        run(r, &opts(grace_hours, dry_run), &TestClock::at(at))
            .await
            .unwrap()
    }

    fn rp(s: &str) -> RepoPath {
        RepoPath::new(s).unwrap()
    }

    /// `Some(text)` writes a file, `None` deletes it.
    async fn commit(
        r: &Repo,
        parents: &[ChangesetId],
        files: &[(&str, Option<&str>)],
    ) -> ChangesetId {
        let mut changes = BTreeMap::new();
        for (p, c) in files {
            let ch = match c {
                Some(t) => FileChange::Modify {
                    content: r
                        .blobs()
                        .put(Bytes::copy_from_slice(t.as_bytes()))
                        .await
                        .unwrap(),
                    kind: FileKind::Regular,
                    size: t.len() as u64,
                },
                None => FileChange::Delete,
            };
            changes.insert(rp(p), ch);
        }
        r.create_changeset(Changeset {
            parents: parents.to_vec(),
            author: "t".into(),
            timestamp: 1,
            message: "m".into(),
            changes,
            extra: BTreeMap::new(),
        })
        .await
        .unwrap()
    }

    async fn merge(r: &Repo, ours: ChangesetId, theirs: ChangesetId) -> ChangesetId {
        let resp = r
            .merge(MergeRequest {
                parents: [ours, theirs],
                message: "merge".into(),
                authorship: Authorship {
                    author: "m".into(),
                    timestamp: Some(5),
                },
                extra: BTreeMap::new(),
            })
            .await
            .unwrap();
        match resp {
            MergeResponse::Merged { id } => id,
            other => panic!("expected clean merge: {other:?}"),
        }
    }

    /// A mark row whose value reads damaged still counts as a mark: it was
    /// written as one. Reading it as no row let a damaged read in condemn
    /// and another in collect delete a referenced tree node (found by the
    /// fault sweep, seed 2897 of `gc_under_faults_never_loses_referenced_data`).
    #[tokio::test]
    async fn a_damaged_mark_row_still_keeps_its_object() {
        let (repo, blobs) = setup();
        let base = commit(&repo, &[], &[("d/x.txt", Some("x\n"))]).await;
        age_all(&blobs).await;
        let opts = GcOptions::default();
        condemn(&repo, &opts, &TestClock::at(now())).await.unwrap();
        let root = repo.root_trees(&[base]).await.unwrap()[0];
        let sub = match repo.read_tree(root).await.unwrap().entries.values().next() {
            Some(TreeEntry::Dir { tree }) => *tree,
            other => panic!("expected d/: {other:?}"),
        };
        repo.meta()
            .put_derived(GC_MARK, &sub, Bytes::from_static(&[7]))
            .await
            .unwrap();
        let r = condemn(&repo, &opts, &TestClock::at(now() + HOUR))
            .await
            .unwrap();
        assert_eq!(r.condemned, 0, "{r:?}");
        let c = collect(&repo, &opts, &TestClock::at(now() + 2 * HOUR))
            .await
            .unwrap();
        assert_eq!(c.deleted, 0, "{c:?}");
        repo.list_files(base, "").await.unwrap();
    }

    /// Stored blobs and tree nodes, leaving out mark segments (ADR 0103).
    async fn objects(blobs: &MemoryBlobStore) -> usize {
        let mut n = 0;
        for m in blobs.list_page(None, usize::MAX).await.unwrap() {
            let data = blobs.get(&m.hash).await.unwrap().unwrap();
            if !crate::gc_segments::is_segment(&m.hash, &data) {
                n += 1;
            }
        }
        n
    }

    /// Age every blob in the store past any grace window.
    async fn age_all(blobs: &MemoryBlobStore) {
        for m in blobs.list_page(None, usize::MAX).await.unwrap() {
            blobs.set_modified(&m.hash, Some(now() - 100 * HOUR));
        }
    }

    async fn all_ids(r: &Repo) -> Vec<ChangesetId> {
        r.meta().list_changesets(None, usize::MAX).await.unwrap()
    }

    /// Every file of every changeset, as (id, path, bytes), read through the
    /// public read path.
    async fn read_everything(r: &Repo) -> Vec<(ChangesetId, String, Bytes)> {
        let mut out = Vec::new();
        for id in all_ids(r).await {
            for f in r.list_files(id, "").await.unwrap() {
                let (_, data) = r
                    .read_file(id, &f.path)
                    .await
                    .unwrap()
                    .expect("listed file is readable");
                out.push((id, f.path.to_string(), data));
            }
        }
        out.sort();
        out
    }

    /// Branching history with merges, deletes, nested dirs, and a file that
    /// exists only in old snapshots.
    async fn build_history(r: &Repo) -> Vec<ChangesetId> {
        let base = commit(
            r,
            &[],
            &[
                ("a.txt", Some("a1\n")),
                ("gone.txt", Some("gone\n")),
                ("d/x.txt", Some("x1\n")),
                ("d/e/y.txt", Some("y1\n")),
            ],
        )
        .await;
        let left1 = commit(r, &[base], &[("a.txt", Some("a2\n")), ("gone.txt", None)]).await;
        let left2 = commit(
            r,
            &[left1],
            &[("d/x.txt", Some("x2\n")), ("l.txt", Some("l\n"))],
        )
        .await;
        let right1 = commit(
            r,
            &[base],
            &[("d/e/y.txt", Some("y2\n")), ("r/new.txt", Some("n\n"))],
        )
        .await;
        let right2 = commit(
            r,
            &[right1],
            &[("r/new.txt", None), ("r2.txt", Some("r2\n"))],
        )
        .await;
        let m1 = merge(r, left2, right2).await;
        let tip = commit(
            r,
            &[m1],
            &[("d/e/y.txt", None), ("final.txt", Some("fin\n"))],
        )
        .await;
        vec![base, left1, left2, right1, right2, m1, tip]
    }

    #[tokio::test]
    async fn never_deletes_anything_reachable_from_history() {
        let (r, blobs) = setup();
        let ids = build_history(&r).await;
        r.meta().cas_ref("main", None, Some(ids[6])).await.unwrap();
        // Unlanded changeset: stored but referenced by no ref.
        let unlanded = commit(&r, &[ids[0]], &[("only-here.txt", Some("unlanded\n"))]).await;
        let before = read_everything(&r).await;
        let blobs_before = objects(&blobs).await;
        assert!(before.iter().any(|(_, p, _)| p == "gone.txt"));
        age_all(&blobs).await;

        // No garbage yet: grace 0 must delete nothing at all.
        let report = gc(&r, 0, false).await;
        assert_eq!(report.collect.deleted, 0);
        assert_eq!(report.condemn.condemned, 0);
        assert_eq!(report.condemn.changesets_scanned, 8);
        assert_eq!(report.condemn.blobs_scanned as usize, blobs_before);
        assert_eq!(report.condemn.marked as usize, blobs_before);
        assert_eq!(objects(&blobs).await, blobs_before);

        // Add garbage of every kind, then collect.
        let orphan = r.blobs().put(Bytes::from("orphan upload")).await.unwrap();
        let orphan_tree = TreeNode {
            entries: BTreeMap::from([(
                "f".to_string(),
                TreeEntry::File {
                    content: orphan,
                    kind: FileKind::Regular,
                    size: 13,
                },
            )]),
        };
        r.blobs()
            .put_with_hash(orphan_tree.hash(), Bytes::from(orphan_tree.encode()))
            .await
            .unwrap();
        // A commit that fails validation after uploading its blob.
        let failed = Changeset {
            parents: vec![ids[0]],
            author: "t".into(),
            timestamp: 1,
            message: "bad".into(),
            changes: BTreeMap::from([
                (
                    rp("never.txt"),
                    FileChange::Modify {
                        content: r.blobs().put(Bytes::from("failed commit")).await.unwrap(),
                        kind: FileKind::Regular,
                        size: 13,
                    },
                ),
                (rp("absent.txt"), FileChange::Delete),
            ]),
            extra: BTreeMap::new(),
        };
        assert!(r.create_changeset(failed).await.is_err());
        age_all(&blobs).await;
        let report = gc(&r, 24, false).await;
        assert_eq!(report.collect.deleted, 3, "{report:?}");
        assert_eq!(objects(&blobs).await, blobs_before);
        assert!(!blobs.contains(&orphan).await.unwrap());
        assert!(!blobs.contains(&orphan_tree.hash()).await.unwrap());

        assert_eq!(read_everything(&r).await, before);
        assert!(r
            .read_file(unlanded, &rp("only-here.txt"))
            .await
            .unwrap()
            .is_some());
        // Idempotent.
        let again = gc(&r, 0, false).await;
        assert_eq!(again.collect.deleted, 0);
        assert_eq!(read_everything(&r).await, before);
    }

    #[tokio::test]
    async fn derived_trees_are_rebuilt_not_trusted_missing() {
        // Tree nodes of old snapshots survive even when only the changesets
        // (not derived root trees) were stored, e.g. after a derived-data wipe.
        let (r, blobs) = setup();
        let ids = build_history(&r).await;
        let before = read_everything(&r).await;
        // A fresh Repo over the same blobs but a meta store with only the
        // changesets: root trees are derived during the mark phase.
        let meta = Arc::new(MemoryMetaStore::new());
        for id in &ids {
            meta.put_changeset(&r.get_changeset(*id).await.unwrap())
                .await
                .unwrap();
        }
        let r2 = Repo::new(blobs.clone(), meta);
        age_all(&blobs).await;
        let report = gc(&r2, 0, false).await;
        assert_eq!(report.collect.deleted, 0);
        assert_eq!(read_everything(&r2).await, before);
    }

    /// The mark computes the roots of changesets without a `root_tree` row
    /// and stores none: a root computed from a bad read lives for one run.
    /// A row in the middle of a chain is where the chain above it starts.
    #[tokio::test]
    async fn the_mark_stores_no_root_tree_row() {
        use crate::derived::{DerivedKind, Generation, RootTree};
        let (r, blobs) = setup();
        let ids = build_history(&r).await;
        let before = read_everything(&r).await;
        let mut want = Vec::new();
        for id in &ids {
            want.push(r.root_tree(*id).await.unwrap());
        }
        let meta = Arc::new(MemoryMetaStore::new());
        for id in &ids {
            meta.put_changeset(&r.get_changeset(*id).await.unwrap())
                .await
                .unwrap();
        }
        // left2 keeps its row: the merge and the tip start from it.
        let mid = ids[2];
        meta.put_derived(RootTree::NAME, &mid.0, Bytes::copy_from_slice(&want[2].0))
            .await
            .unwrap();
        let rows = |kind: &'static str| {
            let meta = meta.clone();
            async move { meta.list_derived(kind, None, usize::MAX).await.unwrap() }
        };
        let r2 = Repo::new(blobs.clone(), meta.clone());

        let mut memo = HashMap::new();
        let mut stats = MarkStats::default();
        let got = mark_roots(&r2, &ids, &mut memo, &mut stats).await.unwrap();
        let got: Vec<Hash> = got.into_iter().map(|r| r.0).collect();
        assert_eq!(got, want);
        assert_eq!(stats.roots_computed, memo.len() as u64);
        assert_eq!(memo.len(), ids.len() - 1, "every root but the stored one");
        assert!(!memo.contains_key(&mid));

        age_all(&blobs).await;
        let report = gc(&r2, 0, false).await;
        assert_eq!(report.collect.deleted, 0);
        // No row for a changeset the mark computed above `mid`. Created
        // lazily (the lazy-read sweep forces it), `mid`'s tree is derived
        // under `mid` when the mark walks it, which may store the rows of
        // the first-parent ancestors that hold its nodes (ADR 0069); with
        // stored trees nothing is derived.
        let stored: HashSet<Hash> = rows(RootTree::NAME)
            .await
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert!(stored.contains(&mid.0));
        let holders: HashSet<Hash> = [ids[0], ids[1], mid].iter().map(|c| c.0).collect();
        let lazy = r.lazy_create;
        for id in &ids {
            if *id == mid || !stored.contains(&id.0) {
                continue;
            }
            assert!(
                lazy && holders.contains(&id.0),
                "a root_tree row was stored for {id}, which the mark computed"
            );
        }
        assert!(rows(Generation::NAME).await.is_empty());
        assert_eq!(read_everything(&r2).await, before);
    }

    /// A `root_tree` row that does not decode is not used by the mark, even
    /// after a read computed that root and keeps it cached: the mark
    /// computes the root itself (counting and warning), leaves the row as
    /// it is, and collects nothing a changeset reaches.
    #[tokio::test]
    async fn the_mark_computes_the_root_of_a_row_that_does_not_decode() {
        use crate::derived::{DerivedKind, RootTree};
        let (r, blobs) = setup();
        let ids = build_history(&r).await;
        r.meta().cas_ref("main", None, Some(ids[6])).await.unwrap();
        let before = read_everything(&r).await;
        let mut want = Vec::new();
        for id in &ids {
            want.push(r.root_tree(*id).await.unwrap());
        }
        // left2, the merge and the tip.
        let bad = [ids[2], ids[5], ids[6]];
        for id in &bad {
            r.meta()
                .put_derived(RootTree::NAME, &id.0, Bytes::from_static(b"bad"))
                .await
                .unwrap();
        }
        let r2 = Repo::new(blobs.clone(), r.meta().clone());
        assert_eq!(r2.root_tree(ids[6]).await.unwrap(), want[6]);
        assert_eq!(r2.cached_root(ids[6]), Some(want[6]));

        let mut memo = HashMap::new();
        let mut stats = MarkStats::default();
        let got = mark_roots(&r2, &ids, &mut memo, &mut stats).await.unwrap();
        let got: Vec<Hash> = got.into_iter().map(|r| r.0).collect();
        assert_eq!(got, want);
        assert_eq!(stats.root_rows_undecodable, 3);
        for id in &bad {
            assert!(memo.contains_key(id), "{id} computed by the mark");
        }

        age_all(&blobs).await;
        let report = gc(&r2, 0, false).await;
        assert_eq!(report.collect.deleted, 0);
        for id in &bad {
            assert_eq!(
                r.meta().get_derived(RootTree::NAME, &id.0).await.unwrap(),
                Some(Bytes::from_static(b"bad"))
            );
        }
        let r3 = Repo::new(blobs.clone(), r.meta().clone());
        assert_eq!(read_everything(&r3).await, before);
    }

    /// An empty changeset above a lazily created one (ADR 0069) has its
    /// anchor's tree as its root, and nothing of that tree is stored: the
    /// mark reads it under the anchor, whose row is kept. With every row
    /// above the anchor gone and a fresh handle (no cached lazy roots), the
    /// mark used to read it under no changeset and fail.
    #[tokio::test]
    async fn an_empty_changeset_above_a_lazy_anchor_is_marked() {
        use crate::derived::{DerivedKind, RootTree};
        let blobs = Arc::new(MemoryBlobStore::new());
        let meta = Arc::new(MemoryMetaStore::new());
        let r = Repo::new(blobs.clone(), meta.clone()).with_lazy_create_trees(true);
        let base = commit(&r, &[], &[("d/e/a.txt", Some("a\n"))]).await;
        let anchor = commit(&r, &[base], &[("d/e/b.txt", Some("b\n"))]).await;
        let empty = commit(&r, &[anchor], &[]).await;
        let top = commit(&r, &[empty], &[]).await;
        let after = commit(&r, &[top], &[("d/c.txt", Some("c\n"))]).await;
        let anchor_root = r.root_tree(anchor).await.unwrap();
        assert_eq!(r.root_tree(empty).await.unwrap(), anchor_root);
        let r = Repo::new(blobs.clone(), meta.clone()).with_lazy_create_trees(true);
        assert!(
            blobs.get(&anchor_root).await.unwrap().is_none(),
            "the anchor's root node is stored; the test needs it lazy"
        );
        let above: Vec<Hash> = [empty, top, after].iter().map(|id| id.0).collect();
        meta.delete_derived_keys(&[RootTree::NAME], &above)
            .await
            .unwrap();
        age_all(&blobs).await;
        let report = gc(&r, 0, false).await;
        assert_eq!(report.collect.deleted, 0);
        assert_eq!(report.condemn.roots_computed, 3);
        let mut stored = meta
            .list_derived(RootTree::NAME, None, usize::MAX)
            .await
            .unwrap()
            .into_iter()
            .map(|(k, _)| k)
            .collect::<Vec<_>>();
        stored.sort();
        let mut kept = vec![base.0, anchor.0];
        kept.sort();
        assert_eq!(stored, kept, "the mark stored a root_tree row");
        for (id, name) in [(empty, "d/e/a.txt"), (top, "d/e/b.txt"), (after, "d/c.txt")] {
            assert!(r.read_file(id, &rp(name)).await.unwrap().is_some());
        }
    }

    /// The no-op `Modify` counter counts a client's changes once, as they
    /// are created; gc's applies of the same changes do not count again.
    #[tokio::test]
    async fn gc_leaves_the_noop_modify_count_alone() {
        use crate::derived::{DerivedKind, RootTree};
        let (r, blobs) = setup();
        let base = commit(&r, &[], &[("a.txt", Some("a\n"))]).await;
        // A Modify that writes what the parent has: one no-op.
        let same = commit(&r, &[base], &[("a.txt", Some("a\n"))]).await;
        let created = crate::tree_ops::noop_modifies_noted();
        assert_eq!(created, 1, "the create counted it");
        r.meta()
            .delete_derived_keys(&[RootTree::NAME], &[same.0])
            .await
            .unwrap();
        let r2 = Repo::new(blobs.clone(), r.meta().clone());
        age_all(&blobs).await;
        let report = gc(&r2, 0, false).await;
        assert_eq!(report.condemn.roots_computed, 1, "gc applied the changes");
        assert_eq!(crate::tree_ops::noop_modifies_noted(), created);
    }

    #[tokio::test]
    async fn grace_window_protects_young_orphans() {
        let (r, blobs) = setup();
        commit(&r, &[], &[("a.txt", Some("a\n"))]).await;
        let orphan = r.blobs().put(Bytes::from("fresh upload")).await.unwrap();
        age_all(&blobs).await;
        blobs.set_modified(&orphan, Some(now() - HOUR));

        let report = gc(&r, 24, false).await;
        assert_eq!(
            (report.collect.deleted, report.condemn.kept_by_grace),
            (0, 1)
        );
        assert!(blobs.contains(&orphan).await.unwrap());

        // Re-uploading a stale orphan restarts its clock.
        blobs.set_modified(&orphan, Some(now() - 30 * HOUR));
        r.blobs().put(Bytes::from("fresh upload")).await.unwrap();
        let report = gc(&r, 24, false).await;
        assert_eq!(
            (report.collect.deleted, report.condemn.kept_by_grace),
            (0, 1)
        );

        blobs.set_modified(&orphan, Some(now() - 25 * HOUR));
        let report = gc(&r, 24, false).await;
        assert_eq!(
            (report.collect.deleted, report.collect.deleted_bytes),
            (1, 12)
        );
        assert!(!blobs.contains(&orphan).await.unwrap());
    }

    #[tokio::test]
    async fn orphan_becomes_live_if_a_changeset_references_it() {
        let (r, blobs) = setup();
        let base = commit(&r, &[], &[("a.txt", Some("a\n"))]).await;
        let h = r.blobs().put(Bytes::from("late commit")).await.unwrap();
        age_all(&blobs).await;
        // The client finally commits, long after upload.
        let id = r
            .create_changeset(Changeset {
                parents: vec![base],
                author: "t".into(),
                timestamp: 1,
                message: "late".into(),
                changes: BTreeMap::from([(
                    rp("late.txt"),
                    FileChange::Modify {
                        content: h,
                        kind: FileKind::Regular,
                        size: 11,
                    },
                )]),
                extra: BTreeMap::new(),
            })
            .await
            .unwrap();
        let report = gc(&r, 0, false).await;
        assert_eq!(report.collect.deleted, 0);
        assert!(r.read_file(id, &rp("late.txt")).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn dry_run_writes_nothing() {
        let (r, blobs) = setup();
        commit(&r, &[], &[("a.txt", Some("a\n"))]).await;
        let orphan = r.blobs().put(Bytes::from("orphan")).await.unwrap();
        age_all(&blobs).await;
        let n = objects(&blobs).await;
        let report = gc(&r, 0, true).await;
        assert_eq!(
            (report.condemn.condemned, report.condemn.condemned_bytes),
            (1, 6)
        );
        assert_eq!(report.collect, CollectReport::default());
        assert_eq!(objects(&blobs).await, n);
        for kind in [BLOB_CONDEMNED, BLOB_RESCUE, BLOB_DOOM] {
            assert!(r.meta().get_derived(kind, &orphan).await.unwrap().is_none());
        }

        // A dry collect of a real condemnation changes nothing either.
        let t = now() + 100;
        condemn(&r, &opts(0, false), &TestClock::at(t))
            .await
            .unwrap();
        let dry = collect(&r, &opts(0, true), &TestClock::at(t + FENCE))
            .await
            .unwrap();
        assert_eq!((dry.deleted, dry.deleted_bytes), (1, 6));
        assert_eq!(objects(&blobs).await, n);
        assert!(r
            .meta()
            .get_derived(BLOB_DOOM, &orphan)
            .await
            .unwrap()
            .is_none());

        let report = gc_at(&r, 0, false, t + 100).await;
        assert_eq!(report.collect.deleted, 1);
        assert_eq!(objects(&blobs).await, n - 1);
    }

    #[tokio::test]
    async fn unknown_mtime_is_kept_unless_grace_is_zero() {
        let (r, blobs) = setup();
        commit(&r, &[], &[("a.txt", Some("a\n"))]).await;
        let orphan = r.blobs().put(Bytes::from("mystery")).await.unwrap();
        blobs.set_modified(&orphan, None);
        let report = gc(&r, 24, false).await;
        assert_eq!(
            (report.collect.deleted, report.condemn.kept_unknown_mtime),
            (0, 1)
        );
        assert!(blobs.contains(&orphan).await.unwrap());
        let report = gc(&r, 0, false).await;
        assert_eq!(report.collect.deleted, 1);
        assert!(!blobs.contains(&orphan).await.unwrap());
    }

    #[tokio::test]
    async fn pages_through_more_than_one_page_of_blobs() {
        let (r, blobs) = setup();
        commit(&r, &[], &[("a.txt", Some("a\n"))]).await;
        for i in 0..(PAGE * 2 + 17) {
            r.blobs()
                .put(Bytes::from(format!("orphan {i}")))
                .await
                .unwrap();
        }
        age_all(&blobs).await;
        let report = gc(&r, 1, false).await;
        assert_eq!(report.collect.deleted as usize, PAGE * 2 + 17);
        assert_eq!(report.condemn.blobs_scanned as usize, PAGE * 2 + 17 + 2);
        assert_eq!(objects(&blobs).await, 2);
    }

    #[tokio::test]
    async fn missing_tree_node_aborts_without_deleting() {
        let (r, blobs) = setup();
        let id = commit(&r, &[], &[("d/a.txt", Some("a\n"))]).await;
        let orphan = r.blobs().put(Bytes::from("orphan")).await.unwrap();
        age_all(&blobs).await;
        let sub = match r
            .read_tree(r.root_tree(id).await.unwrap())
            .await
            .unwrap()
            .entries["d"]
        {
            TreeEntry::Dir { tree } => tree,
            _ => unreachable!(),
        };
        blobs.delete(&sub).await.unwrap();
        let clock = TestClock::at(now());
        assert!(run(&r, &opts(0, false), &clock).await.is_err());
        assert!(blobs.contains(&orphan).await.unwrap());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("0").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("30m").unwrap(), Duration::from_secs(1800));
        assert_eq!(parse_duration("24h").unwrap(), Duration::from_secs(86400));
        assert_eq!(parse_duration("7d").unwrap(), Duration::from_secs(604800));
        assert_eq!(parse_duration("45").unwrap(), Duration::from_secs(45));
        for bad in ["", "h", "-1h", "1.5h", "5x", "1h30m"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

    /// A client told "present" may reference an old orphan without uploading
    /// it again; GC must not delete it out from under the coming changeset.
    #[tokio::test]
    async fn claimed_orphan_survives_until_claim_expires() {
        let (repo, blobs) = setup();
        let orphan = blobs
            .put(Bytes::from_static(b"shared content\n"))
            .await
            .unwrap();
        blobs.set_modified(&orphan, Some(now() - 100 * HOUR));
        let absent = Hash::of_blob(b"never uploaded");

        assert_eq!(
            repo.missing_blobs(&[orphan, absent]).await.unwrap(),
            [absent]
        );
        assert!(repo
            .meta()
            .get_derived(BLOB_CLAIM, &absent)
            .await
            .unwrap()
            .is_none());

        let r = gc(&repo, 24, false).await;
        assert_eq!((r.collect.deleted, r.condemn.kept_by_claim), (0, 1));
        assert!(blobs.contains(&orphan).await.unwrap());

        // The client's changeset arrives after the run: the blob is live now.
        commit_existing(&repo, orphan, 15).await;
        let r = gc_at(&repo, 24, false, now() + 48 * HOUR).await;
        assert_eq!(r.collect.deleted, 0);

        // A claim that is never followed up expires with the grace window.
        let stale = blobs.put(Bytes::from_static(b"abandoned\n")).await.unwrap();
        blobs.set_modified(&stale, Some(now() - 100 * HOUR));
        repo.missing_blobs(&[stale]).await.unwrap();
        let r = gc_at(&repo, 24, false, now() + 48 * HOUR).await;
        assert_eq!((r.collect.deleted, r.condemn.kept_by_claim), (1, 0));
        assert!(!blobs.contains(&stale).await.unwrap());
    }

    async fn claim_at(r: &Repo, h: &Hash) -> Option<i64> {
        r.meta()
            .get_derived(BLOB_CLAIM, h)
            .await
            .unwrap()
            .map(|v| decode_time(BLOB_CLAIM, &v).unwrap())
    }

    /// Claims older than the grace window plus the fence are deleted by a
    /// condemn; younger ones, ones inside the margin and ones that do not
    /// decode stay, and a dry run deletes none. Pruning changes no decision:
    /// the blob whose claim went was condemned anyway.
    #[tokio::test]
    async fn condemn_prunes_expired_claims_and_keeps_fresh_ones() {
        let (r, blobs, expired_orphan, _) = orphan_setup("expired claim\n").await;
        let t = now();
        let cutoff = t - 24 * HOUR;
        let fresh = blobs
            .put(Bytes::from_static(b"fresh claim\n"))
            .await
            .unwrap();
        blobs.set_modified(&fresh, Some(t - 100 * HOUR));
        // Claimed by a dedup check just now: an old orphan a client may be
        // about to reference.
        r.missing_blobs(&[fresh]).await.unwrap();
        let row = |k: u8, v: Bytes| DerivedRow::new(BLOB_CLAIM, Hash([k; 32]), v);
        r.meta()
            .put_derived_many(&[
                // Expired for this condemn, but inside the fence margin.
                row(1, time_value(cutoff - 1)),
                row(2, time_value(cutoff - FENCE)),
                // Expired past the margin.
                row(3, time_value(cutoff - FENCE - 1)),
                row(4, time_value(0)),
                DerivedRow::new(BLOB_CLAIM, expired_orphan, time_value(t - 100 * HOUR)),
                // Undecodable: condemn treats it as protecting, so it stays.
                row(5, Bytes::from_static(&[1, 2, 3])),
            ])
            .await
            .unwrap();
        let count = || async { r.meta().count_derived(BLOB_CLAIM).await.unwrap() };
        assert_eq!(count().await, 7);

        let dry = condemn(&r, &opts(24, true), &TestClock::at(t))
            .await
            .unwrap();
        assert_eq!((dry.claims_pruned, dry.kept_by_claim), (0, 1));
        assert_eq!(count().await, 7);

        let rep = condemn(&r, &opts(24, false), &TestClock::at(t))
            .await
            .unwrap();
        assert_eq!(
            (rep.claims_pruned, rep.kept_by_claim, rep.condemned),
            (3, 1, 1),
            "{rep:?}"
        );
        assert_eq!(count().await, 4);
        for k in [1, 2] {
            assert!(claim_at(&r, &Hash([k; 32])).await.is_some(), "{k}");
        }
        for k in [3, 4] {
            assert!(claim_at(&r, &Hash([k; 32])).await.is_none(), "{k}");
        }
        assert!(claim_at(&r, &fresh).await.is_some());
        assert!(claim_at(&r, &expired_orphan).await.is_none());
        assert!(r
            .meta()
            .get_derived(BLOB_CLAIM, &Hash([5; 32]))
            .await
            .unwrap()
            .is_some());
        assert!(r.blob_condemned_now(&expired_orphan).await.unwrap());
        assert!(!r.blob_condemned_now(&fresh).await.unwrap());

        // The collect a fence later deletes the orphan and keeps the claimed
        // blob; a run a day later prunes the claims it has since outlived.
        let col = collect(&r, &opts(24, false), &TestClock::at(t + FENCE))
            .await
            .unwrap();
        assert_eq!(col.deleted, 1, "{col:?}");
        assert!(blobs.contains(&fresh).await.unwrap());
        let later = condemn(&r, &opts(24, false), &TestClock::at(t + 25 * HOUR))
            .await
            .unwrap();
        assert_eq!(later.claims_pruned, 3, "{later:?}");
        assert_eq!(count().await, 1, "only the undecodable row is left");
    }

    /// The prune pages through more claims than fit in one listing.
    #[tokio::test]
    async fn claim_prune_pages_through_every_claim() {
        let (r, _) = setup();
        let t = now();
        let n = 2 * PRUNE_PAGE + 1;
        let mut rows: Vec<DerivedRow> = (0..n)
            .map(|i| {
                let key = Hash::of_blob(format!("claim {i}").as_bytes());
                DerivedRow::new(BLOB_CLAIM, key, time_value(t - 100 * HOUR))
            })
            .collect();
        let fresh = Hash::of_blob(b"fresh");
        rows.push(DerivedRow::new(BLOB_CLAIM, fresh, time_value(t)));
        r.meta().put_derived_many(&rows).await.unwrap();
        let rep = condemn(&r, &opts(24, false), &TestClock::at(t))
            .await
            .unwrap();
        assert_eq!(rep.claims_pruned, n as u64);
        assert_eq!(r.meta().count_derived(BLOB_CLAIM).await.unwrap(), 1);
        assert!(claim_at(&r, &fresh).await.is_some());
    }

    /// An upload or dedup check that rewrites a claim between the prune's
    /// listing and its delete keeps it: the delete is conditional on the
    /// value listed, and the claim then protects its blob as before.
    #[tokio::test]
    async fn a_claim_refreshed_while_pruning_is_kept() {
        let inner = MemoryMetaStore::new();
        let race = Arc::new(Mutex::new(None::<Hash>));
        let meta = Arc::new(RefreshingMeta {
            inner,
            refresh: race.clone(),
            steal: Default::default(),
            stolen: Default::default(),
        });
        let blobs = Arc::new(MemoryBlobStore::new());
        let r = Repo::new(blobs.clone(), meta);
        commit(&r, &[], &[("a.txt", Some("a\n"))]).await;
        let orphan = blobs.put(Bytes::from_static(b"reused\n")).await.unwrap();
        age_all(&blobs).await;
        let t = now() + 1000;
        r.meta()
            .put_derived(BLOB_CLAIM, &orphan, time_value(t - 100 * HOUR))
            .await
            .unwrap();
        *race.lock().unwrap() = Some(orphan);

        let rep = condemn(&r, &opts(24, false), &TestClock::at(t))
            .await
            .unwrap();
        // This run found the claim expired and condemned the blob; the
        // racing dedup check found it condemned and so did not claim it.
        // Here the race is forced past that check, as a claim written by a
        // check that read the fence before the condemnation would be.
        assert_eq!(rep.claims_pruned, 0, "{rep:?}");
        assert!(race.lock().unwrap().is_none(), "the hook ran");
        let at = claim_at(&r, &orphan).await.unwrap();
        assert!(at > t - HOUR, "the refreshed claim stays: {at}");

        // The refreshed claim keeps protecting its blob at the next condemn,
        // and is pruned once it has expired in turn.
        let rep = condemn(&r, &opts(24, false), &TestClock::at(t + HOUR))
            .await
            .unwrap();
        assert_eq!((rep.kept_by_claim, rep.claims_pruned), (1, 0), "{rep:?}");
        let rep = condemn(&r, &opts(24, false), &TestClock::at(t + 30 * HOUR))
            .await
            .unwrap();
        assert_eq!(rep.claims_pruned, 1, "{rep:?}");
        assert!(claim_at(&r, &orphan).await.is_none());
    }

    /// A run that loses the gc lease part way through the prune stops before
    /// its next delete; the claims it did not reach are pruned by the next.
    #[tokio::test(start_paused = true)]
    async fn a_prune_that_loses_the_lease_stops_and_the_next_finishes() {
        use std::sync::atomic::Ordering;
        let steal = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let meta = Arc::new(RefreshingMeta {
            inner: MemoryMetaStore::new(),
            refresh: Default::default(),
            steal: steal.clone(),
            stolen: Default::default(),
        });
        let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
        let t = now();
        let n = 2 * PRUNE_PAGE;
        let rows: Vec<DerivedRow> = (0..n)
            .map(|i| {
                let key = Hash::of_blob(format!("claim {i}").as_bytes());
                DerivedRow::new(BLOB_CLAIM, key, time_value(t - 100 * HOUR))
            })
            .collect();
        r.meta().put_derived_many(&rows).await.unwrap();
        steal.store(true, Ordering::SeqCst);
        let e = condemn(&r, &opts(24, false), &TestClock::at(t))
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Conflict(_)), "{e}");
        let left = r.meta().count_derived(BLOB_CLAIM).await.unwrap();
        assert_eq!(left, (n - PRUNE_PAGE) as u64, "only the first page went");

        steal.store(false, Ordering::SeqCst);
        meta.stolen.store(false, Ordering::SeqCst);
        let rep = condemn(&r, &opts(24, false), &TestClock::at(t))
            .await
            .unwrap();
        assert_eq!(rep.claims_pruned, left);
        assert_eq!(r.meta().count_derived(BLOB_CLAIM).await.unwrap(), 0);
    }

    /// A run with a short grace prunes the claims of blobs it keeps for
    /// another reason (here an unknown modification time). A later run with
    /// a longer grace may then condemn such a blob although a client was
    /// told it exists within that grace: the client is told "missing blob"
    /// and uploads it again, which rescues it. Nothing referenced is lost.
    #[tokio::test]
    async fn a_short_grace_prune_costs_at_most_a_reupload() {
        let (r, blobs) = setup();
        let t = now();
        let data = Bytes::from_static(b"kept by unknown age\n");
        let blob = blobs.put(data.clone()).await.unwrap();
        blobs.set_modified(&blob, None);
        r.meta()
            .put_derived(BLOB_CLAIM, &blob, time_value(t - 3 * HOUR))
            .await
            .unwrap();
        let short = condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        assert_eq!(
            (
                short.kept_unknown_mtime,
                short.claims_pruned,
                short.condemned
            ),
            (1, 1, 0),
            "{short:?}"
        );
        // The store now reports an old modification time (say a repack).
        blobs.set_modified(&blob, Some(t - 100 * HOUR));
        let normal = condemn(&r, &opts(24, false), &TestClock::at(t + 60))
            .await
            .unwrap();
        assert_eq!(
            (normal.kept_by_claim, normal.condemned),
            (0, 1),
            "{normal:?}"
        );
        // The client's next check hears "missing" and it uploads again.
        assert_eq!(r.missing_blobs(&[blob]).await.unwrap(), [blob]);
        r.put_blob(data).await.unwrap();
        assert!(!r.blob_condemned_now(&blob).await.unwrap());
        assert!(r.missing_blobs(&[blob]).await.unwrap().is_empty());
    }

    /// Rewrites the claim of one blob with the current time just before a
    /// conditional delete of claims runs, as a racing request would.
    struct RefreshingMeta {
        inner: MemoryMetaStore,
        refresh: Arc<Mutex<Option<Hash>>>,
        /// When set, listing a second page of claims makes the gc lease
        /// lost: renewals then answer that another holder has it.
        steal: Arc<std::sync::atomic::AtomicBool>,
        stolen: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl MetaStore for RefreshingMeta {
        async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
            self.inner.put_changeset(cs).await
        }
        async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
            self.inner.get_changeset(id).await
        }
        async fn list_changesets(
            &self,
            after: Option<ChangesetId>,
            limit: usize,
        ) -> Result<Vec<ChangesetId>> {
            self.inner.list_changesets(after, limit).await
        }
        async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
            self.inner.get_ref(name).await
        }
        async fn cas_ref_logged(
            &self,
            name: &str,
            expected: Option<ChangesetId>,
            new: Option<ChangesetId>,
            ctx: &leep_core::RefUpdateContext,
        ) -> Result<bool> {
            self.inner.cas_ref_logged(name, expected, new, ctx).await
        }
        async fn find_lands(
            &self,
            name: &str,
            ids: &[leep_core::LandId],
        ) -> Result<Vec<Option<leep_core::LandRecord>>> {
            self.inner.find_lands(name, ids).await
        }
        async fn ref_log(
            &self,
            name: Option<&str>,
            before_seq: Option<u64>,
            limit: usize,
        ) -> Result<Vec<leep_core::RefLogEntry>> {
            self.inner.ref_log(name, before_seq, limit).await
        }
        async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>> {
            self.inner.list_refs().await
        }
        async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
            self.inner.get_derived(kind, key).await
        }
        async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
            self.inner.put_derived(kind, key, value).await
        }
        async fn put_derived_many(&self, rows: &[DerivedRow]) -> Result<()> {
            self.inner.put_derived_many(rows).await
        }
        async fn cas_derived(
            &self,
            kind: &str,
            key: &Hash,
            expected: Option<&[u8]>,
            new: Bytes,
        ) -> Result<bool> {
            self.inner.cas_derived(kind, key, expected, new).await
        }
        async fn list_derived(
            &self,
            kind: &str,
            after: Option<Hash>,
            limit: usize,
        ) -> Result<Vec<(Hash, Bytes)>> {
            use std::sync::atomic::Ordering;
            if kind == BLOB_CLAIM && after.is_some() && self.steal.load(Ordering::SeqCst) {
                self.stolen.store(true, Ordering::SeqCst);
                // Let the renewer find the lease gone.
                tokio::time::sleep(crate::gc_lease::GC_LEASE_RENEW * 2).await;
            }
            self.inner.list_derived(kind, after, limit).await
        }
        async fn delete_derived_keys(&self, kinds: &[&str], keys: &[Hash]) -> Result<u64> {
            self.inner.delete_derived_keys(kinds, keys).await
        }
        fn supports_leases(&self) -> bool {
            true
        }
        async fn lease(
            &self,
            key: &leep_core::LeaseKey,
            timing: leep_core::LeaseTiming,
        ) -> Result<Option<leep_core::Lease>> {
            self.inner.lease(key, timing).await
        }
        async fn acquire_lease(
            &self,
            claim: &leep_core::LeaseClaim<'_>,
            timing: leep_core::LeaseTiming,
        ) -> Result<leep_core::Lease> {
            self.inner.acquire_lease(claim, timing).await
        }
        async fn renew_leases(
            &self,
            holder: &str,
            held: &[(leep_core::LeaseKey, u64)],
            timing: leep_core::LeaseTiming,
        ) -> Result<Vec<Option<Duration>>> {
            if self.stolen.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(vec![None; held.len()]);
            }
            self.inner.renew_leases(holder, held, timing).await
        }
        async fn release_lease(
            &self,
            key: &leep_core::LeaseKey,
            holder: &str,
            epoch: u64,
        ) -> Result<bool> {
            self.inner.release_lease(key, holder, epoch).await
        }
        async fn delete_derived_values(&self, kind: &str, rows: &[(Hash, Bytes)]) -> Result<u64> {
            let take = self.refresh.lock().unwrap().take();
            if let (BLOB_CLAIM, Some(h)) = (kind, take) {
                self.inner
                    .put_derived(BLOB_CLAIM, &h, time_value(unix_now() + 1000))
                    .await?;
            }
            self.inner.delete_derived_values(kind, rows).await
        }
    }

    async fn commit_existing(r: &Repo, content: Hash, size: u64) {
        let mut changes = BTreeMap::new();
        changes.insert(
            rp("reused.txt"),
            FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size,
            },
        );
        r.create_changeset(Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 1,
            message: "reuse".into(),
            changes,
            extra: BTreeMap::new(),
        })
        .await
        .unwrap();
    }

    /// An aged, unreferenced blob in a repo that has one commit.
    async fn orphan_setup(content: &'static str) -> (Repo, Arc<MemoryBlobStore>, Hash, i64) {
        let (r, blobs) = setup();
        commit(&r, &[], &[("a.txt", Some("a\n"))]).await;
        let orphan = blobs.put(Bytes::from(content)).await.unwrap();
        age_all(&blobs).await;
        (r, blobs, orphan, now() + 1000)
    }

    fn client_commit(content: Hash, size: u64, path: &str) -> Changeset {
        Changeset {
            parents: vec![],
            author: "t".into(),
            timestamp: 1,
            message: "m".into(),
            changes: BTreeMap::from([(
                rp(path),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size,
                },
            )]),
            extra: BTreeMap::new(),
        }
    }

    fn is_missing_blob<T>(r: Result<T>) -> bool {
        matches!(r, Err(Error::Invalid(m)) if m.starts_with("missing blob"))
    }

    #[tokio::test]
    async fn row_encodings_are_stable() {
        // Golden bytes: changing them orphans every condemnation.
        assert_eq!(
            &time_value(1_700_000_000)[..],
            [0, 0, 0, 0, 0x65, 0x53, 0xf1, 0x00]
        );
        assert_eq!(
            &doom_value(1_700_000_000, Doom::Deleting)[..],
            [0, 0, 0, 0, 0x65, 0x53, 0xf1, 0x00, 0]
        );
        assert_eq!(doom_value(1, Doom::Abandoned)[8], 1);
        assert_eq!(doom_value(1, Doom::Deleted)[8], 2);
        assert_eq!(
            &seen_value(1_700_000_000, 1_700_000_001)[..],
            [0, 0, 0, 0, 0x65, 0x53, 0xf1, 0x00, 0, 0, 0, 0, 0x65, 0x53, 0xf1, 0x01]
        );
        assert_eq!(decode_seen(&seen_value(-5, 7)), Some((-5, 7)));
        assert!(decode_seen(&[0; 15]).is_none());
        assert_eq!(
            decode_doom(&doom_value(-5, Doom::Deleted)).unwrap(),
            (-5, Doom::Deleted)
        );
        assert!(decode_doom(&[0; 8]).is_err());
        assert!(decode_doom(&[0, 0, 0, 0, 0, 0, 0, 0, 9]).is_err());
        assert!(decode_time(BLOB_RESCUE, &[1, 2, 3]).is_err());

        let (r, _, orphan, t) = orphan_setup("golden").await;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        let row = r.meta().get_derived(BLOB_CONDEMNED, &orphan).await.unwrap();
        assert_eq!(row.unwrap().as_ref(), t.to_be_bytes());
    }

    #[tokio::test]
    async fn untouched_condemned_orphan_is_deleted_after_the_fence() {
        let (r, blobs, orphan, t) = orphan_setup("orphan").await;
        let c = condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        assert_eq!((c.condemned, c.condemned_bytes), (1, 6));
        assert!(blobs.contains(&orphan).await.unwrap());

        // Too early: the fence has not passed.
        let early = collect(&r, &opts(1, false), &TestClock::at(t + FENCE - 1))
            .await
            .unwrap();
        assert_eq!((early.deleted, early.fence_pending), (0, 1));
        assert!(blobs.contains(&orphan).await.unwrap());

        // A separate process, later: condemnation age comes from the row.
        let done = collect(&r, &opts(1, false), &TestClock::at(t + FENCE))
            .await
            .unwrap();
        assert_eq!((done.deleted, done.deleted_bytes), (1, 6));
        assert!(!blobs.contains(&orphan).await.unwrap());
        // The next run has nothing left, and a deleted blob is still missing.
        assert_eq!(gc_at(&r, 1, false, t + 2 * FENCE).await.collect.deleted, 0);
        assert_eq!(r.missing_blobs(&[orphan]).await.unwrap(), [orphan]);
    }

    /// The fence rows of a deleted blob go once a collect first saw it
    /// deleted at least the retention ago, counted from the delete, not the
    /// condemnation: a blob condemned long ago keeps its rows through the
    /// collect that deletes it, so an upload racing that delete still finds
    /// the condemnation and writes the blob again. A later condemnation of
    /// the same hash keeps its rows; an upload after the prune is new.
    #[tokio::test]
    async fn fence_rows_of_deleted_blobs_are_pruned_a_retention_after_the_delete() {
        let (r, blobs, orphan, t) = orphan_setup("pruned").await;
        let rows = |r: Repo, h: Hash| async move {
            let mut n = 0;
            for kind in [BLOB_CONDEMNED, BLOB_RESCUE, BLOB_DOOM, BLOB_DOOM_SEEN] {
                n += usize::from(r.meta().get_derived(kind, &h).await.unwrap().is_some());
            }
            n
        };
        let retention = secs(FENCE_ROW_RETENTION);
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        let c = decode_time(
            BLOB_CONDEMNED,
            &r.meta()
                .get_derived(BLOB_CONDEMNED, &orphan)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        // Deleted more than a retention after its condemnation: the same
        // collect prunes nothing.
        let del = t + retention + FENCE;
        let rep = collect(&r, &opts(1, false), &TestClock::at(del))
            .await
            .unwrap();
        assert_eq!((rep.deleted, rep.fence_rows_pruned), (1, 0));
        assert!(!blobs.contains(&orphan).await.unwrap());
        assert_eq!(rows(r.clone(), orphan).await, 2);
        // An upload whose write raced the delete finds the condemnation and
        // the doom, and writes the blob again.
        r.rescue(orphan, Bytes::from("pruned"), c).await.unwrap();
        assert!(blobs.contains(&orphan).await.unwrap());
        blobs.delete(&orphan).await.unwrap();
        // The next collect records the delete as seen; within the retention
        // of that, nothing goes.
        let seen = del + FENCE;
        let rep = collect(&r, &opts(1, false), &TestClock::at(seen))
            .await
            .unwrap();
        assert_eq!(rep.fence_rows_pruned, 0);
        assert!(r
            .meta()
            .get_derived(BLOB_DOOM_SEEN, &orphan)
            .await
            .unwrap()
            .is_some());
        let rep = collect(&r, &opts(1, false), &TestClock::at(seen + retention - 1))
            .await
            .unwrap();
        assert_eq!(rep.fence_rows_pruned, 0);
        // A second orphan deleted later keeps its rows when the first goes.
        let late = blobs.put(Bytes::from("later")).await.unwrap();
        age_all(&blobs).await;
        let done = gc_at(&r, 1, false, seen + retention).await;
        assert!(!blobs.contains(&late).await.unwrap());
        assert_eq!(done.collect.fence_rows_pruned, 1);
        assert_eq!(rows(r.clone(), orphan).await, 0);
        assert!(rows(r.clone(), late).await >= 2);
        // Uploaded again: no condemnation stands in the way.
        assert_eq!(r.missing_blobs(&[orphan]).await.unwrap(), [orphan]);
        blobs.put(Bytes::from("pruned")).await.unwrap();
        assert!(r.missing_blobs(&[orphan]).await.unwrap().is_empty());

        // The later orphan: its delete is seen, then it is uploaded again
        // (through the rescue path), orphaned and condemned anew. Its stale
        // seen row (the old condemnation) is not trusted: the collect that
        // deletes it again prunes nothing, and the next one records the new
        // delete as seen from then.
        let t2 = seen + retention + FENCE;
        collect(&r, &opts(1, false), &TestClock::at(t2))
            .await
            .unwrap();
        let seen_of = |r: Repo, h: Hash| async move {
            decode_seen(
                &r.meta()
                    .get_derived(BLOB_DOOM_SEEN, &h)
                    .await
                    .unwrap()
                    .unwrap(),
            )
            .unwrap()
        };
        let (old_epoch, _) = seen_of(r.clone(), late).await;
        r.rescue(late, Bytes::from("later"), old_epoch)
            .await
            .unwrap();
        assert!(blobs.contains(&late).await.unwrap());
        age_all(&blobs).await;
        let t3 = t2 + 2 * retention;
        let again = gc_at(&r, 1, false, t3).await;
        assert!(!blobs.contains(&late).await.unwrap());
        assert_eq!(again.collect.fence_rows_pruned, 0, "{again:?}");
        let rep = collect(&r, &opts(1, false), &TestClock::at(t3 + 2 * FENCE))
            .await
            .unwrap();
        assert_eq!(rep.fence_rows_pruned, 0);
        let (epoch, at) = seen_of(r.clone(), late).await;
        assert!(epoch > old_epoch, "rewritten for the new condemnation");
        assert_eq!(at, t3 + 2 * FENCE);

        // Stored again with no rescue (bypassing the fence) and deleted for
        // the same condemnation: the earlier sighting does not count.
        let (epoch_now, seen_at) = seen_of(r.clone(), late).await;
        blobs.put(Bytes::from("later")).await.unwrap();
        age_all(&blobs).await;
        let t4 = seen_at + retention + FENCE;
        let rep = collect(&r, &opts(1, false), &TestClock::at(t4))
            .await
            .unwrap();
        // (The first orphan, uploaded and deleted again earlier, goes now.)
        assert_eq!(rep.deleted, 1, "{rep:?}");
        assert!(!blobs.contains(&late).await.unwrap());
        assert!(r
            .meta()
            .get_derived(BLOB_CONDEMNED, &late)
            .await
            .unwrap()
            .is_some());
        assert!(r
            .meta()
            .get_derived(BLOB_DOOM_SEEN, &late)
            .await
            .unwrap()
            .is_none());
        let rep = collect(&r, &opts(1, false), &TestClock::at(t4 + FENCE))
            .await
            .unwrap();
        assert_eq!(rep.fence_rows_pruned, 0);
        assert_eq!(seen_of(r.clone(), late).await, (epoch_now, t4 + FENCE));
        let at = t4 + FENCE;

        // A prune killed between its two deletes: the condemnation is gone,
        // the doom and seen rows are left. The next collect finishes.
        r.meta()
            .delete_derived_keys(&[BLOB_CONDEMNED], &[late])
            .await
            .unwrap();
        let rep = collect(&r, &opts(1, false), &TestClock::at(at + retention))
            .await
            .unwrap();
        assert_eq!(rep.fence_rows_pruned, 1);
        assert_eq!(rows(r.clone(), late).await, 0);
    }

    #[tokio::test]
    async fn changeset_stored_during_the_fence_keeps_the_blob() {
        let (r, blobs, orphan, t) = orphan_setup("raced commit").await;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        // A request that passed its check before the condemnation stores its
        // changeset now.
        let id = r
            .store_server_changeset(client_commit(orphan, 12, "raced.txt"))
            .await
            .unwrap();
        let done = collect(&r, &opts(1, false), &TestClock::at(t + FENCE))
            .await
            .unwrap();
        assert_eq!((done.deleted, done.rescued_by_reference), (0, 1));
        assert!(blobs.contains(&orphan).await.unwrap());
        assert!(r.read_file(id, &rp("raced.txt")).await.unwrap().is_some());
        // The condemnation is cleared, so clients can reuse the blob again.
        assert!(r.missing_blobs(&[orphan]).await.unwrap().is_empty());
        r.create_changeset(client_commit(orphan, 12, "again.txt"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn reupload_during_the_fence_rescues() {
        let (r, blobs, orphan, t) = orphan_setup("same bytes").await;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        assert_eq!(r.missing_blobs(&[orphan]).await.unwrap(), [orphan]);
        assert_eq!(r.put_blob(Bytes::from("same bytes")).await.unwrap(), orphan);
        assert!(r.missing_blobs(&[orphan]).await.unwrap().is_empty());
        r.create_changeset(client_commit(orphan, 10, "b.txt"))
            .await
            .unwrap();

        // Even if the commit never comes, the blob survives this run.
        let (r2, blobs2, orphan2, t2) = orphan_setup("same bytes 2").await;
        condemn(&r2, &opts(1, false), &TestClock::at(t2))
            .await
            .unwrap();
        r2.put_blob(Bytes::from("same bytes 2")).await.unwrap();
        let done = collect(&r2, &opts(1, false), &TestClock::at(t2 + FENCE))
            .await
            .unwrap();
        assert_eq!((done.deleted, done.rescued_by_claim), (0, 1));
        assert!(blobs2.contains(&orphan2).await.unwrap());
        assert!(blobs.contains(&orphan).await.unwrap());

        // Condemned again later (the upload's grace has run out): the new
        // condemnation is newer than the rescue, so it counts again.
        let late = t2 + 2 * 24 * 3600;
        let again = condemn(&r2, &opts(1, false), &TestClock::at(late))
            .await
            .unwrap();
        assert_eq!(again.condemned, 1);
        assert_eq!(r2.missing_blobs(&[orphan2]).await.unwrap(), [orphan2]);
    }

    /// A blob sent in a batch (ADR 0134) is claimed like one sent alone:
    /// an old orphan sent again survives the run that would have taken it,
    /// a condemned one sent during the fence is rescued, and the claim
    /// expires with the same grace window.
    #[tokio::test]
    async fn a_batch_upload_claims_and_rescues_like_a_put() {
        let (r, blobs, orphan, t) = orphan_setup("batched bytes").await;
        let alone = Bytes::from_static(b"sent alone");
        let put = r.put_blob(alone.clone()).await.unwrap();
        let item = |s: &'static str| {
            (
                Hash::of_blob(s.as_bytes()),
                Bytes::from_static(s.as_bytes()),
            )
        };
        assert_eq!(
            r.put_blob_batch(vec![item("batched bytes"), item("other")])
                .await
                .unwrap(),
            2
        );
        let (batched, single) = (claim_at(&r, &orphan).await, claim_at(&r, &put).await);
        assert!(batched.is_some() && single.is_some());
        assert!(
            (batched.unwrap() - single.unwrap()).abs() <= 5,
            "same claim time"
        );
        let r1 = gc(&r, 24, false).await;
        assert_eq!(r1.collect.deleted, 0);
        assert!(blobs.contains(&orphan).await.unwrap());
        // The claim runs out with the grace window, as a PUT's does.
        let later = gc_at(&r, 24, false, now() + 48 * HOUR).await;
        assert!(later.collect.deleted >= 1);
        assert!(!blobs.contains(&orphan).await.unwrap());
        assert!(!blobs.contains(&put).await.unwrap());

        // Condemned, then sent in a batch during the fence: rescued.
        let (r2, blobs2, orphan2, t2) = orphan_setup("batched 2").await;
        condemn(&r2, &opts(1, false), &TestClock::at(t2))
            .await
            .unwrap();
        assert_eq!(r2.missing_blobs(&[orphan2]).await.unwrap(), [orphan2]);
        r2.put_blob_batch(vec![item("batched 2")]).await.unwrap();
        assert!(r2.missing_blobs(&[orphan2]).await.unwrap().is_empty());
        let done = collect(&r2, &opts(1, false), &TestClock::at(t2 + FENCE))
            .await
            .unwrap();
        assert_eq!((done.deleted, done.rescued_by_claim), (0, 1));
        assert!(blobs2.contains(&orphan2).await.unwrap());
        let _ = t;
    }

    /// Stores the first `keep` items of each `put_many` and then fails, as
    /// a backend writing a batch item by item that fails part way; once
    /// `failing` is cleared it stores as the memory store under it does.
    struct PartWay {
        inner: MemoryBlobStore,
        keep: usize,
        failing: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl BlobStore for PartWay {
        async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
            self.inner.put_with_hash(hash, data).await
        }

        async fn put_many(&self, items: Vec<(Hash, Bytes)>) -> Result<Vec<Hash>> {
            if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
                for (h, d) in items.into_iter().take(self.keep) {
                    self.inner.put_with_hash(h, d).await?;
                }
                return Err(Error::Storage("the disk went away part way".into()));
            }
            self.inner.put_many(items).await
        }

        async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
            self.inner.get(hash).await
        }

        async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
            self.inner.list_page(after, limit).await
        }

        async fn delete(&self, hash: &Hash) -> Result<()> {
            self.inner.delete(hash).await
        }
    }

    /// A batch the store fails part way is an error, with what it wrote
    /// stored but not claimed: claims are written after every blob is.
    /// That is safe because the client got no success and sends the batch
    /// again, which stores and claims every blob (ADR 0134).
    #[tokio::test]
    async fn a_batch_failed_part_way_is_claimed_when_sent_again() {
        let blobs = Arc::new(PartWay {
            inner: MemoryBlobStore::new(),
            keep: 2,
            failing: true.into(),
        });
        let r = Repo::new(blobs.clone(), Arc::new(MemoryMetaStore::new()));
        let items: Vec<(Hash, Bytes)> = (0..5)
            .map(|i| {
                let d = Bytes::from(format!("part way {i}"));
                (Hash::of_blob(&d), d)
            })
            .collect();
        let e = r.put_blob_batch(items.clone()).await.unwrap_err();
        assert!(matches!(e, Error::Storage(_)), "{e}");
        let mut stored = 0;
        for (h, _) in &items {
            stored += usize::from(blobs.inner.contains(h).await.unwrap());
            assert!(
                claim_at(&r, h).await.is_none(),
                "{h} claimed by a failed batch"
            );
        }
        assert_eq!(stored, 2, "written part way, so stored");
        blobs
            .failing
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(r.put_blob_batch(items.clone()).await.unwrap(), 5);
        for (h, _) in &items {
            assert!(blobs.inner.contains(h).await.unwrap());
            assert!(claim_at(&r, h).await.is_some(), "{h} not claimed");
        }
    }

    /// One blob that does not hash to its hash refuses the whole batch
    /// before anything is written or claimed.
    #[tokio::test]
    async fn a_bad_blob_refuses_the_whole_batch() {
        let (r, blobs) = setup();
        let good = (Hash::of_blob(b"good"), Bytes::from_static(b"good"));
        let bad = (Hash::of_blob(b"claimed"), Bytes::from_static(b"actual"));
        let e = r.put_blob_batch(vec![good.clone(), bad]).await.unwrap_err();
        assert!(matches!(e, Error::Invalid(_)), "{e}");
        assert!(!blobs.contains(&good.0).await.unwrap());
        assert!(claim_at(&r, &good.0).await.is_none());
    }

    #[tokio::test]
    async fn condemned_blob_is_missing_unclaimed_and_rejected_in_commits() {
        let (r, blobs, orphan, t) = orphan_setup("condemned").await;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        let claim_before = r.meta().get_derived(BLOB_CLAIM, &orphan).await.unwrap();
        assert_eq!(r.missing_blobs(&[orphan]).await.unwrap(), [orphan]);
        assert_eq!(
            r.meta().get_derived(BLOB_CLAIM, &orphan).await.unwrap(),
            claim_before
        );
        assert!(is_missing_blob(
            r.create_changeset(client_commit(orphan, 9, "c.txt")).await
        ));
        // Untouched, so the collect deletes it despite the failed attempts.
        let done = collect(&r, &opts(1, false), &TestClock::at(t + FENCE))
            .await
            .unwrap();
        assert_eq!(done.deleted, 1);
        assert!(!blobs.contains(&orphan).await.unwrap());
    }

    #[tokio::test]
    async fn crashed_run_leaves_harmless_rows() {
        let (r, blobs, orphan, t) = orphan_setup("crash").await;
        let c = condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        assert_eq!(c.condemned, 1);
        // A later run keeps the original condemnation and then collects.
        let report = gc_at(&r, 1, false, t + 3600).await;
        assert_eq!(report.condemn.already_condemned, 1);
        assert_eq!(report.condemn.condemned, 0);
        assert_eq!(report.collect.deleted, 1);
        assert!(!blobs.contains(&orphan).await.unwrap());

        // A crash between "announce" and "delete" is finished by a re-run.
        let (r, blobs, orphan, t) = orphan_setup("crash 2").await;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        r.meta()
            .put_derived(BLOB_DOOM, &orphan, doom_value(t, Doom::Deleting))
            .await
            .unwrap();
        let done = collect(&r, &opts(1, false), &TestClock::at(t + FENCE))
            .await
            .unwrap();
        assert_eq!(done.deleted, 1);
        assert!(!blobs.contains(&orphan).await.unwrap());
        let state = r.fence_state(&orphan).await.unwrap();
        assert_eq!(state.doom_state(), Some(Doom::Deleted));

        // A condemnation rescued before the crash stays rescued.
        let (r, blobs, orphan, t) = orphan_setup("crash 3").await;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        r.put_blob(Bytes::from("crash 3")).await.unwrap();
        let done = gc_at(&r, 1, false, t + 10).await;
        assert_eq!(done.collect.deleted, 0);
        assert!(blobs.contains(&orphan).await.unwrap());
    }

    #[tokio::test]
    async fn zero_fence_needs_an_explicit_opt_out() {
        let (r, blobs, orphan, t) = orphan_setup("no fence").await;
        let mut o = opts(1, false);
        o.fence = Duration::ZERO;
        assert!(run(&r, &o, &TestClock::at(t)).await.is_err());
        assert!(collect(&r, &o, &TestClock::at(t)).await.is_err());
        assert!(blobs.contains(&orphan).await.unwrap());
        // Condemning alone needs no fence, and a dry run never collects.
        o.dry_run = true;
        run(&r, &o, &TestClock::at(t)).await.unwrap();
        o.dry_run = false;
        o.unsafe_no_fence = true;
        let report = run(&r, &o, &TestClock::at(t)).await.unwrap();
        assert_eq!(report.collect.deleted, 1);
    }

    #[tokio::test]
    async fn upload_waits_for_an_announced_delete() {
        let (r, blobs, orphan, t) = orphan_setup("announced").await;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        r.meta()
            .put_derived(BLOB_DOOM, &orphan, doom_value(t, Doom::Deleting))
            .await
            .unwrap();
        let up = {
            let r = r.clone();
            tokio::spawn(async move { r.put_blob(Bytes::from("announced")).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !up.is_finished(),
            "upload must wait while a delete is announced"
        );
        // Collect saw the rescue and gave up.
        r.meta()
            .put_derived(BLOB_DOOM, &orphan, doom_value(t, Doom::Abandoned))
            .await
            .unwrap();
        assert_eq!(up.await.unwrap().unwrap(), orphan);
        assert!(blobs.contains(&orphan).await.unwrap());
    }

    type DeleteHook = Box<dyn Fn(Hash) + Send + Sync>;

    /// A blob store that lets a test act just before each delete, the moment
    /// after collect's final check.
    struct HookedBlobs {
        inner: Arc<MemoryBlobStore>,
        before_delete: Mutex<Option<DeleteHook>>,
    }

    #[async_trait]
    impl BlobStore for HookedBlobs {
        async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
            self.inner.put_with_hash(hash, data).await
        }
        async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
            self.inner.get(hash).await
        }
        async fn contains(&self, hash: &Hash) -> Result<bool> {
            self.inner.contains(hash).await
        }
        async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
            self.inner.list_page(after, limit).await
        }
        async fn delete(&self, hash: &Hash) -> Result<()> {
            let spawned = match self.before_delete.lock().unwrap().as_ref() {
                Some(f) => {
                    f(*hash);
                    true
                }
                None => false,
            };
            if spawned {
                // Let the spawned client run up to its first wait.
                tokio::task::yield_now().await;
            }
            self.inner.delete(hash).await
        }
    }

    /// A client that uploads and commits `data`, retrying like the CLI does
    /// when the server says a blob is missing.
    async fn client_flow(r: Repo, data: String, path: String) -> bool {
        for _ in 0..3 {
            let h = r.put_blob(Bytes::from(data.clone())).await.unwrap();
            let cs = client_commit(h, data.len() as u64, &path);
            match r.create_changeset(cs).await {
                Ok(_) => return true,
                Err(Error::Invalid(m)) if m.starts_with("missing blob") => continue,
                Err(e) => panic!("{e}"),
            }
        }
        false
    }

    fn hooked_repo() -> (Repo, Arc<HookedBlobs>, Arc<MemoryBlobStore>) {
        let mem = Arc::new(MemoryBlobStore::new());
        let hooked = Arc::new(HookedBlobs {
            inner: mem.clone(),
            before_delete: Mutex::new(None),
        });
        let repo = Repo::new(hooked.clone(), Arc::new(MemoryMetaStore::new()));
        (repo, hooked, mem)
    }

    /// No stored changeset may point at a blob or tree that is gone. A tree
    /// node created lazily (ADR 0069) is never stored, so what counts is that
    /// it still reads, and that a repository with cold caches finds every
    /// file of every changeset.
    async fn assert_no_dangling(r: &Repo) {
        for h in full_mark(r).await {
            if h == TreeNode::empty_hash() || r.blobs().contains(&h).await.unwrap() {
                continue;
            }
            assert!(r.read_tree(h).await.is_ok(), "dangling {h}");
        }
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        let mut after = None;
        loop {
            let ids = r.meta().list_changesets(after, 1000).await.unwrap();
            let Some(last) = ids.last().copied() else {
                break;
            };
            for id in ids {
                for f in cold.list_files(id, "").await.unwrap() {
                    let present = r.blobs().contains(&f.content).await.unwrap();
                    assert!(present, "{id} lost {} at {}", f.content, f.path);
                }
            }
            after = Some(last);
        }
    }

    #[tokio::test]
    async fn upload_racing_the_final_delete_is_not_lost() {
        let (r, hooked, mem) = hooked_repo();
        let base = r.put_blob(Bytes::from("base")).await.unwrap();
        r.create_changeset(client_commit(base, 4, "base.txt"))
            .await
            .unwrap();
        let victim = mem.put(Bytes::from("victim")).await.unwrap();
        age_all(&mem).await;
        let t = now() + 1000;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();

        let handles = Arc::new(Mutex::new(Vec::new()));
        let (rr, hs) = (r.clone(), handles.clone());
        *hooked.before_delete.lock().unwrap() = Some(Box::new(move |h| {
            assert_eq!(h, victim);
            hs.lock().unwrap().push(tokio::spawn(client_flow(
                rr.clone(),
                "victim".into(),
                "late.txt".into(),
            )));
        }));
        let done = collect(&r, &opts(1, false), &TestClock::at(t + FENCE))
            .await
            .unwrap();
        // The upload arrived after collect's final check, so collect deleted
        // and the upload noticed and wrote the blob again.
        assert_eq!(done.deleted, 1);
        let hs: Vec<_> = handles.lock().unwrap().drain(..).collect();
        assert_eq!(hs.len(), 1);
        for h in hs {
            assert!(h.await.unwrap());
        }
        assert!(mem.contains(&victim).await.unwrap());
        assert_no_dangling(&r).await;
    }

    /// A collect that died after deleting and before saying so: nothing lists
    /// the blobs, yet the next collect settles them, and an upload of one is
    /// taken at once instead of being told to retry for another day.
    #[tokio::test(start_paused = true)]
    async fn the_next_collect_settles_deletes_of_blobs_already_gone() {
        let mem = Arc::new(MemoryBlobStore::new());
        let r = Repo::new(mem.clone(), Arc::new(MemoryMetaStore::new()));
        let mut all = Vec::new();
        for i in 0..3 {
            all.push(mem.put(Bytes::from(format!("{i}"))).await.unwrap());
        }
        age_all(&mem).await;
        let t = now() + 1000;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        for h in &all {
            r.meta()
                .put_derived(BLOB_DOOM, h, doom_value(t, Doom::Deleting))
                .await
                .unwrap();
            mem.delete(h).await.unwrap();
        }
        let early = r.put_blob(Bytes::from("0")).await.unwrap_err();
        assert!(matches!(early, Error::Conflict(_)), "{early}");
        mem.delete(&all[0]).await.unwrap();

        let began = tokio::time::Instant::now();
        let clock = Ticking(t + FENCE, began);
        let done = collect(&r, &opts(1, false), &clock).await.unwrap();
        assert_eq!((done.finished_from_earlier, done.deleted), (3, 0));
        // Not before a fence: their deletes may still be on their way.
        assert!(began.elapsed() >= Duration::from_secs(FENCE as u64));
        let began = tokio::time::Instant::now();
        for (i, h) in all.iter().enumerate() {
            assert_eq!(r.put_blob(Bytes::from(format!("{i}"))).await.unwrap(), *h);
            assert!(mem.contains(h).await.unwrap());
            assert!(r.missing_blobs(&[*h]).await.unwrap().is_empty());
        }
        assert!(began.elapsed() < Duration::from_secs(1));
        let again = collect(&r, &opts(1, false), &Ticking(t + FENCE, began))
            .await
            .unwrap();
        assert_eq!((again.finished_from_earlier, again.deleted), (0, 0));
    }

    /// The same content was deleted for this condemnation once before, longer
    /// ago than the retention. The collect that settles the second delete must
    /// leave the rows: an upload waiting on it has yet to read them.
    #[tokio::test(start_paused = true)]
    async fn a_settled_delete_of_a_gone_blob_keeps_its_rows() {
        let mem = Arc::new(MemoryBlobStore::new());
        let r = Repo::new(mem.clone(), Arc::new(MemoryMetaStore::new()));
        let victim = mem.put(Bytes::from("victim")).await.unwrap();
        age_all(&mem).await;
        let (t, o) = (now() + 1000, opts(1, false));
        condemn(&r, &o, &TestClock::at(t)).await.unwrap();
        for at in [t + FENCE, t + FENCE + 1] {
            collect(&r, &o, &TestClock::at(at)).await.unwrap();
        }
        r.meta()
            .put_derived(BLOB_DOOM, &victim, doom_value(t, Doom::Deleting))
            .await
            .unwrap();
        let later = t + FENCE + secs(FENCE_ROW_RETENTION) + 100;
        let report = collect(&r, &o, &Ticking(later, tokio::time::Instant::now()))
            .await
            .unwrap();
        assert_eq!(report.finished_from_earlier, 1);
        let state = r.fence_state(&victim).await.unwrap();
        assert!(state.is_condemned(), "{report:?}");
        assert_eq!(state.doom_state(), Some(Doom::Deleted));
    }

    /// A repo whose blob `content` was condemned at the returned time and
    /// whose delete a dead collect announced.
    async fn announced(content: &'static str) -> (Arc<MemoryBlobStore>, Repo, Hash, i64) {
        let mem = Arc::new(MemoryBlobStore::new());
        let r = Repo::new(mem.clone(), Arc::new(MemoryMetaStore::new()));
        let hash = mem.put(Bytes::from(content)).await.unwrap();
        age_all(&mem).await;
        let t = now() + 1000;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        r.meta()
            .put_derived(BLOB_DOOM, &hash, doom_value(t, Doom::Deleting))
            .await
            .unwrap();
        (mem, r, hash, t)
    }

    /// Announced, stored and condemned, but too young for this collect's
    /// fence: settling it would end the announcement of a delete still to
    /// come. The next collect's listing deletes it.
    #[tokio::test(start_paused = true)]
    async fn an_announced_blob_still_stored_is_left_to_the_listing() {
        let (mem, r, hash, t) = announced("stored").await;
        let long = GcOptions {
            fence: Duration::from_secs(2 * FENCE as u64),
            ..opts(1, false)
        };
        let clock = Ticking(t + FENCE, tokio::time::Instant::now());
        let first = collect(&r, &long, &clock).await.unwrap();
        assert_eq!(
            (first.fence_pending, first.finished_from_earlier),
            (1, 0),
            "{first:?}"
        );
        let state = r.fence_state(&hash).await.unwrap();
        assert_eq!(state.doom_state(), Some(Doom::Deleting));
        assert!(mem.contains(&hash).await.unwrap());

        let clock = Ticking(t + 3 * FENCE, tokio::time::Instant::now());
        let second = collect(&r, &long, &clock).await.unwrap();
        assert_eq!((second.deleted, second.finished_from_earlier), (1, 0));
        assert!(!mem.contains(&hash).await.unwrap());
    }

    /// The blob was gone when collect listed, and an upload stores it again
    /// while collect waits: the settle pass finds it stored and rescued.
    #[tokio::test(start_paused = true)]
    async fn an_upload_during_the_wait_is_answered_and_kept() {
        let (mem, r, hash, t) = announced("back").await;
        mem.delete(&hash).await.unwrap();
        let up = tokio::spawn({
            let r = r.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(FENCE as u64 - 5)).await;
                r.put_blob(Bytes::from("back")).await
            }
        });
        let clock = Ticking(t + FENCE, tokio::time::Instant::now());
        let done = collect(&r, &opts(1, false), &clock).await.unwrap();
        assert_eq!((done.finished_from_earlier, done.deleted), (1, 0));
        assert!(!up.is_finished(), "it waited for the settle");
        assert_eq!(up.await.unwrap().unwrap(), hash);
        let state = r.fence_state(&hash).await.unwrap();
        assert_eq!(state.doom_state(), Some(Doom::Deleted));
        assert!(!state.is_condemned());
        assert!(mem.contains(&hash).await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn more_announced_deletes_than_a_page_are_settled_in_one_collect() {
        let (_, r, _, t) = announced("one").await;
        let n = 2 * PRUNE_PAGE + 1;
        let rows: Vec<DerivedRow> = (0..n)
            .flat_map(|i| {
                let key = Hash::of_blob(format!("gone {i}").as_bytes());
                [
                    DerivedRow::new(BLOB_CONDEMNED, key, time_value(t)),
                    DerivedRow::new(BLOB_DOOM, key, doom_value(t, Doom::Deleting)),
                ]
            })
            .collect();
        r.meta().put_derived_many(&rows).await.unwrap();
        let began = tokio::time::Instant::now();
        let done = collect(&r, &opts(1, false), &Ticking(t + FENCE, began))
            .await
            .unwrap();
        assert_eq!((done.finished_from_earlier, done.deleted), (n as u64, 1));
        assert!(
            began.elapsed() < Duration::from_secs(2 * FENCE as u64),
            "one wait for all of them"
        );
        for row in rows.iter().filter(|row| row.kind == BLOB_DOOM) {
            let v = r.meta().get_derived(BLOB_DOOM, &row.key).await.unwrap();
            assert_eq!(v.unwrap().last(), Some(&(Doom::Deleted as u8)));
        }
    }

    /// The lease lapses between the settle pass reading a blob's state and
    /// writing the settlement: the write belongs to the next holder.
    #[tokio::test(start_paused = true)]
    async fn a_lease_lost_before_the_settle_writes_nothing() {
        use leep_testkit::{Fault, FaultPlan, FaultyBlobStore, FaultyMetaStore, Op};
        let (mem, r, hash, t) = announced("lost").await;
        mem.delete(&hash).await.unwrap();
        // The wait ends at 20 s; nothing is renewed after the acquire, so
        // the run is dropped at 50 s, inside this existence check.
        let plan = FaultPlan::new(1);
        for call in 2..100 {
            plan.script(Op::Lease, call, Fault::Fail);
        }
        plan.script(Op::Contains, 1, Fault::Delay(Duration::from_secs(60)));
        let failing = Repo::new(
            Arc::new(FaultyBlobStore::new(mem, plan.clone())),
            Arc::new(FaultyMetaStore::new(r.meta().clone(), plan)),
        );
        let o = GcOptions {
            fence: Duration::from_secs(20),
            ..opts(1, false)
        };
        let began = tokio::time::Instant::now();
        let err = collect(&failing, &o, &Ticking(t + FENCE, began))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("lease"), "{err}");
        assert!(began.elapsed() >= Duration::from_secs(50));
        tokio::time::sleep(Duration::from_secs(60)).await;
        let state = r.fence_state(&hash).await.unwrap();
        assert_eq!(state.doom_state(), Some(Doom::Deleting));
    }

    /// A row left from before the blob was condemned again refuses nobody.
    /// Collect must not wait a fence for it, this time and every time after.
    #[tokio::test(start_paused = true)]
    async fn an_announcement_for_an_older_condemnation_costs_no_wait() {
        let (_, r, hash, t) = announced("again").await;
        r.meta()
            .put_derived_many(&[
                DerivedRow::new(BLOB_CONDEMNED, hash, time_value(t + 1)),
                DerivedRow::new(BLOB_RESCUE, hash, time_value(t + 1)),
            ])
            .await
            .unwrap();
        assert!(r.missing_blobs(&[hash]).await.unwrap().is_empty());
        let began = tokio::time::Instant::now();
        let done = collect(&r, &opts(1, false), &Ticking(t + 2 * FENCE, began))
            .await
            .unwrap();
        assert_eq!((done.finished_from_earlier, done.deleted), (0, 0));
        assert!(began.elapsed() < Duration::from_secs(1));
    }

    /// A collect whose delete stalls past its lease, an upload of the same
    /// bytes that waits for it, and the next collect, which settles the
    /// announced delete and so answers the upload: the stalled delete must
    /// not take the blob then. Either it never went out (an object store
    /// client still retrying), or it did and is applied much later.
    #[tokio::test(start_paused = true)]
    async fn a_delete_held_past_the_lease_spares_a_later_upload() {
        use leep_testkit::{Fault, FaultPlan, FaultyMetaStore, Op};
        let ttl = crate::gc_lease::GC_LEASE_TTL;
        let fence = Duration::from_secs(FENCE as u64);
        for (sent, after) in [
            (false, ttl * 2),
            (false, ttl + fence * 2),
            (true, ttl * 2),
            // As late as it can be and still be waited out.
            (true, ttl + fence),
        ] {
            let origin = tokio::time::Instant::now();
            let shared: Arc<dyn MetaStore> = Arc::new(
                MemoryMetaStore::new()
                    .with_lease_clock(Arc::new(move || origin.elapsed().as_millis() as i64)),
            );
            // The first collect has the lease, then cannot renew it.
            let plan = FaultPlan::new(1);
            for call in 2..100 {
                plan.script(Op::Lease, call, Fault::Fail);
            }
            let mem = Arc::new(MemoryBlobStore::new());
            let held = Arc::new(HeldDelete {
                inner: mem.clone(),
                reached: tokio::sync::Notify::new(),
                sent,
                after,
            });
            let stalled = Repo::new(
                held.clone(),
                Arc::new(FaultyMetaStore::new(shared.clone(), plan)),
            );
            let r = Repo::new(mem.clone(), shared);

            let victim = mem.put(Bytes::from("victim")).await.unwrap();
            age_all(&mem).await;
            let t = now() + 1000;
            condemn(&r, &opts(1, false), &TestClock::at(t))
                .await
                .unwrap();
            let first = tokio::spawn(async move {
                collect(&stalled, &opts(1, false), &TestClock::at(t + FENCE)).await
            });
            held.reached.notified().await;
            let up = tokio::spawn({
                let r = r.clone();
                async move {
                    loop {
                        match r.put_blob(Bytes::from("victim")).await {
                            Err(Error::Conflict(_)) => continue,
                            done => return done,
                        }
                    }
                }
            });
            tokio::time::sleep(ttl + Duration::from_secs(1)).await;
            let next = Ticking(t + FENCE + 61, tokio::time::Instant::now());
            let second = collect(&r, &opts(1, false), &next).await.unwrap();
            assert_eq!(up.await.unwrap().unwrap(), victim);
            let first = first.await.unwrap();
            assert!(first.is_err(), "sent {sent}: {first:?}");
            tokio::time::sleep(after + fence).await;
            assert!(
                mem.contains(&victim).await.unwrap(),
                "sent {sent}, after {after:?}: an answered upload was deleted; second {second:?}"
            );
        }
    }

    /// A blob rescued from a delete nobody settled, and referenced by nothing
    /// after all, is kept by one clean cycle and gone after the second.
    #[tokio::test(start_paused = true)]
    async fn a_rescued_orphan_is_gone_after_two_clean_cycles() {
        let mem = Arc::new(MemoryBlobStore::new());
        let r = Repo::new(mem.clone(), Arc::new(MemoryMetaStore::new()));
        let orphan = mem.put(Bytes::from("orphan")).await.unwrap();
        age_all(&mem).await;
        let (mut t, o) = (now() + 1000, opts(1, false));
        condemn(&r, &o, &TestClock::at(t)).await.unwrap();
        for (kind, value) in [
            (BLOB_DOOM, doom_value(t, Doom::Deleting)),
            (BLOB_RESCUE, time_value(t)),
        ] {
            r.meta().put_derived(kind, &orphan, value).await.unwrap();
        }
        for (kept, deleted) in [(1, 0), (0, 1), (0, 0)] {
            t += 2 * secs(o.grace);
            let c = condemn(&r, &o, &TestClock::at(t)).await.unwrap();
            t += FENCE + 1;
            let d = collect(&r, &o, &TestClock::at(t)).await.unwrap();
            assert_eq!((c.kept_by_claim, d.deleted), (kept, deleted), "{c:?} {d:?}");
            assert_eq!(mem.contains(&orphan).await.unwrap(), kept == 1);
        }
    }

    /// The blob was deleted for this condemnation before and seen so
    /// more than the retention ago, then came back without an upload. The
    /// collect that settles the second, dead delete as "deleted" must not
    /// prune the rows the waiting upload still reads.
    #[tokio::test(start_paused = true)]
    async fn a_settled_delete_is_not_pruned_under_its_upload() {
        let shared: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new());
        let mem = Arc::new(MemoryBlobStore::new());
        let r = Repo::new(mem.clone(), shared.clone());
        let victim = mem.put(Bytes::from("victim")).await.unwrap();
        age_all(&mem).await;
        let t = now() + 1000;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        let o = opts(1, false);
        collect(&r, &o, &TestClock::at(t + FENCE)).await.unwrap();
        // Seen deleted, then back with its old time.
        collect(&r, &o, &TestClock::at(t + FENCE + 1))
            .await
            .unwrap();
        mem.put(Bytes::from("victim")).await.unwrap();
        age_all(&mem).await;
        // A collect announced its delete and died with it in flight.
        let later = t + FENCE + secs(FENCE_ROW_RETENTION) + 100;
        shared
            .put_derived(BLOB_DOOM, &victim, doom_value(t, Doom::Deleting))
            .await
            .unwrap();
        let up = tokio::spawn({
            let r = r.clone();
            async move {
                loop {
                    match r.put_blob(Bytes::from("victim")).await {
                        Err(Error::Conflict(_)) => continue,
                        done => return done,
                    }
                }
            }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        // It takes effect while the next collect waits the fence.
        let late = tokio::spawn({
            let mem = mem.clone();
            async move {
                // After the upload's last retry stored the bytes again.
                tokio::time::sleep(Duration::from_millis(FENCE as u64 * 1000 - 400)).await;
                assert!(
                    mem.contains(&victim).await.unwrap(),
                    "the late delete has something to take"
                );
                mem.delete(&victim).await.unwrap();
            }
        });
        let next = Ticking(later, tokio::time::Instant::now());
        let report = collect(&r, &o, &next).await.unwrap();
        assert!(late.is_finished(), "the late delete came before the settle");
        late.await.unwrap();
        up.await.unwrap().unwrap();
        assert!(
            mem.contains(&victim).await.unwrap(),
            "answered upload is gone: {report:?}"
        );
    }

    /// A clock that starts at `.0` and follows tokio's.
    struct Ticking(i64, tokio::time::Instant);

    #[async_trait]
    impl Clock for Ticking {
        fn now(&self) -> i64 {
            self.0 + self.1.elapsed().as_secs() as i64
        }
        async fn sleep(&self, d: Duration) {
            tokio::time::sleep(d).await;
        }
    }

    /// A store whose deletes take effect `after` a while: if `sent`, also
    /// when the caller has given up.
    struct HeldDelete {
        inner: Arc<MemoryBlobStore>,
        reached: tokio::sync::Notify,
        sent: bool,
        after: Duration,
    }

    #[async_trait]
    impl BlobStore for HeldDelete {
        async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
            self.inner.put_with_hash(hash, data).await
        }
        async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
            self.inner.get(hash).await
        }
        async fn contains(&self, hash: &Hash) -> Result<bool> {
            self.inner.contains(hash).await
        }
        async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
            self.inner.list_page(after, limit).await
        }
        async fn delete(&self, hash: &Hash) -> Result<()> {
            self.reached.notify_one();
            let (inner, hash, after) = (self.inner.clone(), *hash, self.after);
            let late = async move {
                tokio::time::sleep(after).await;
                inner.delete(&hash).await
            };
            if self.sent {
                tokio::spawn(late).await.unwrap()
            } else {
                late.await
            }
        }
    }

    #[tokio::test]
    async fn acknowledged_upload_exists_after_a_racing_delete() {
        let (r, hooked, mem) = hooked_repo();
        let victim = mem.put(Bytes::from("victim")).await.unwrap();
        age_all(&mem).await;
        let t = now() + 1000;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        let up = Arc::new(Mutex::new(None));
        let (rr, slot) = (r.clone(), up.clone());
        *hooked.before_delete.lock().unwrap() = Some(Box::new(move |_| {
            let r = rr.clone();
            *slot.lock().unwrap() = Some(tokio::spawn(async move {
                r.put_blob(Bytes::from("victim")).await
            }));
        }));
        collect(&r, &opts(1, false), &TestClock::at(t + FENCE))
            .await
            .unwrap();
        let handle = up.lock().unwrap().take().unwrap();
        assert_eq!(handle.await.unwrap().unwrap(), victim);
        assert!(mem.contains(&victim).await.unwrap());
        assert!(r.missing_blobs(&[victim]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn server_merge_may_reuse_a_condemned_blob() {
        let (r, blobs) = setup();
        let base = commit(&r, &[], &[("f.txt", Some("1\n2\n3\n"))]).await;
        let ours = commit(&r, &[base], &[("f.txt", Some("A\n2\n3\n"))]).await;
        let theirs = commit(&r, &[base], &[("f.txt", Some("1\n2\nC\n"))]).await;
        // An orphan that happens to hold the merge result.
        let orphan = blobs.put(Bytes::from("A\n2\nC\n")).await.unwrap();
        age_all(&blobs).await;
        let t = now() + 1000;
        let c = condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        assert_eq!(c.condemned, 1);
        let m = merge(&r, ours, theirs).await;
        let (_, data) = r.read_file(m, &rp("f.txt")).await.unwrap().unwrap();
        assert_eq!(&data[..], b"A\n2\nC\n");
        let done = collect(&r, &opts(1, false), &TestClock::at(t + FENCE))
            .await
            .unwrap();
        assert_eq!(done.deleted, 0);
        assert!(blobs.contains(&orphan).await.unwrap());
        assert_no_dangling(&r).await;
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Random interleavings of uploads, commits, dedup checks, condemnation
    /// and collection, with clients racing the delete itself. No changeset
    /// that was stored may ever lose a blob.
    #[tokio::test]
    async fn random_interleavings_never_lose_a_referenced_blob() {
        for seed in 1..=150u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let (r, hooked, mem) = hooked_repo();
            let names: Vec<String> = (0..6).map(|i| format!("blob {seed} {i}")).collect();
            let mut paths = 0;
            let mut pending: Vec<Changeset> = Vec::new();
            let mut clients: Vec<tokio::task::JoinHandle<bool>> = Vec::new();

            // Some blobs start as live data, some as aged orphans.
            for n in &names {
                match rng.below(3) {
                    0 => {
                        let h = r.put_blob(Bytes::from(n.clone())).await.unwrap();
                        paths += 1;
                        let cs = client_commit(h, n.len() as u64, &format!("seed{paths}"));
                        r.create_changeset(cs).await.unwrap();
                    }
                    1 => {
                        mem.put(Bytes::from(n.clone())).await.unwrap();
                    }
                    _ => {}
                }
            }
            age_all(&mem).await;

            let mut t = now() + 1000;

            // Phase 1: traffic before the condemnation.
            for _ in 0..(2 + rng.below(8)) {
                let n = names[rng.below(names.len())].clone();
                let h = Hash::of_blob(n.as_bytes());
                paths += 1;
                match rng.below(4) {
                    0 => {
                        r.put_blob(Bytes::from(n)).await.unwrap();
                    }
                    1 => {
                        // Several hashes, so the batched checks race GC too.
                        let other = Hash::of_blob(names[rng.below(names.len())].as_bytes());
                        r.missing_blobs(&[h, other]).await.unwrap();
                    }
                    2 => {
                        // Begin a commit: the check passes now, the store comes later.
                        let cs = client_commit(h, n.len() as u64, &format!("q{paths}"));
                        if r.check_reusable(&h, "x").await.is_ok()
                            && r.blobs().contains(&h).await.unwrap()
                        {
                            pending.push(cs);
                        }
                    }
                    _ => {
                        if let Some(cs) = pending.pop() {
                            r.store_server_changeset(cs).await.unwrap();
                        }
                    }
                }
            }
            condemn(&r, &opts(1, false), &TestClock::at(t))
                .await
                .unwrap();
            t += 1;

            // Phase 2: traffic during the fence.
            for _ in 0..(2 + rng.below(8)) {
                let n = names[rng.below(names.len())].clone();
                let h = Hash::of_blob(n.as_bytes());
                paths += 1;
                match rng.below(4) {
                    0 => {
                        r.put_blob(Bytes::from(n)).await.unwrap();
                    }
                    1 => {
                        // Several hashes, so the batched checks race GC too.
                        let other = Hash::of_blob(names[rng.below(names.len())].as_bytes());
                        r.missing_blobs(&[h, other]).await.unwrap();
                    }
                    2 => {
                        let cs = client_commit(h, n.len() as u64, &format!("r{paths}"));
                        // Checked like the server does; may be rejected.
                        let _ = r.create_changeset(cs).await;
                    }
                    _ => {
                        // Requests that began before the condemnation finish
                        // inside the fence.
                        if let Some(cs) = pending.pop() {
                            r.store_server_changeset(cs).await.unwrap();
                        }
                    }
                }
            }
            // The fence guarantees these are done before collect starts.
            for cs in pending.drain(..) {
                r.store_server_changeset(cs).await.unwrap();
            }

            // Phase 3: collect, with clients arriving at the final delete.
            let (rr, hs) = (r.clone(), Arc::new(Mutex::new(Vec::new())));
            let hs2 = hs.clone();
            let flows = rng.below(3) + 1;
            let names2 = names.clone();
            let pick = rng.below(names.len());
            *hooked.before_delete.lock().unwrap() = Some(Box::new(move |h| {
                for k in 0..flows {
                    let n = if k == 0 {
                        names2
                            .iter()
                            .find(|n| Hash::of_blob(n.as_bytes()) == h)
                            .cloned()
                    } else {
                        Some(names2[pick].clone())
                    };
                    if let Some(n) = n {
                        hs2.lock().unwrap().push(tokio::spawn(client_flow(
                            rr.clone(),
                            n,
                            format!("flow{k}-{h}"),
                        )));
                    }
                }
            }));
            collect(&r, &opts(1, false), &TestClock::at(t + FENCE))
                .await
                .unwrap();
            clients.extend(hs.lock().unwrap().drain(..));
            for c in clients {
                assert!(c.await.unwrap(), "seed {seed}: client gave up");
            }
            assert_no_dangling(&r).await;
        }
    }

    // --- incremental marking (ADR 0033) ------------------------------------

    /// What a full mark finds, writing nothing: the oracle.
    async fn full_mark(r: &Repo) -> HashSet<Hash> {
        let mut stats = MarkStats::default();
        mark(r, Mark::Full, false, &mut stats, &[], &None)
            .await
            .unwrap()
            .walked
    }

    async fn assert_marks_agree(r: &Repo, what: &str) -> MarkStats {
        check_mark_closure(r)
            .await
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        let walked = check_incremental_mark(r)
            .await
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        check_mark_closure(r)
            .await
            .unwrap_or_else(|e| panic!("{what}, after an incremental run: {e}"));
        MarkStats {
            changesets_scanned: 0,
            changesets_walked: walked,
            kept_tree_nodes_missing: 0,
            roots_computed: 0,
            root_rows_undecodable: 0,
        }
    }

    #[tokio::test]
    async fn incremental_runs_walk_only_what_is_new() {
        let (r, blobs) = setup();
        let ids = build_history(&r).await;
        age_all(&blobs).await;
        let t = now();
        let first = condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        assert_eq!((first.changesets_walked, first.marked_earlier), (7, 0));
        assert_eq!(first.marked as usize, objects(&blobs).await);

        // Nothing new: nothing walked, every blob known from the record.
        let again = condemn(&r, &opts(1, false), &TestClock::at(t + 1))
            .await
            .unwrap();
        assert_eq!((again.changesets_walked, again.marked), (0, 0));
        assert_eq!(again.marked_earlier as usize, objects(&blobs).await);
        assert_eq!(again.condemned, 0);

        // One new changeset deep in the tree: only its new path is walked.
        let tip = commit(&r, &[ids[6]], &[("d/e/z.txt", Some("z\n"))]).await;
        let c = condemn(&r, &opts(1, false), &TestClock::at(t + 2))
            .await
            .unwrap();
        assert_eq!(c.changesets_walked, 1);
        // The blob and the three new tree nodes on its path (d/e, d, root).
        assert_eq!(c.marked, 4, "{c:?}");
        assert_marks_agree(&r, "after one commit").await;

        // A ref moved backwards or deleted changes nothing: liveness comes
        // from stored changesets, not refs.
        r.meta().cas_ref("main", None, Some(tip)).await.unwrap();
        r.meta()
            .cas_ref("main", Some(tip), Some(ids[0]))
            .await
            .unwrap();
        r.meta().cas_ref("main", Some(ids[0]), None).await.unwrap();
        let c = condemn(&r, &opts(1, false), &TestClock::at(t + 3))
            .await
            .unwrap();
        assert_eq!((c.changesets_walked, c.condemned), (0, 0));

        // A full run walks everything again and agrees.
        let f = condemn_with(&r, &opts(1, false), Mark::Full, &TestClock::at(t + 4))
            .await
            .unwrap();
        assert_eq!(f.changesets_walked as usize, all_ids(&r).await.len());
        assert_eq!(
            (f.marked as usize, f.marked_earlier),
            (objects(&blobs).await, 0)
        );
    }

    #[tokio::test]
    async fn dry_run_marks_without_recording() {
        let (r, blobs) = setup();
        build_history(&r).await;
        age_all(&blobs).await;
        let d = condemn(&r, &opts(1, true), &TestClock::at(now()))
            .await
            .unwrap();
        assert_eq!(d.marked as usize, objects(&blobs).await);
        assert!(r
            .meta()
            .list_derived(GC_MARK, None, 10)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            crate::gc_segments::read_manifest(&r).await.unwrap(),
            crate::gc_segments::ManifestRead::Absent
        );
        assert!(stored_segments(&blobs).await.is_empty());
    }

    // --- mark segments (ADR 0103) -------------------------------------------

    /// Below the cap, each live segment holds less than half the marks of
    /// the one before it; at the cap, neighbours stay apart.
    fn assert_capped_geometric(m: &crate::gc_segments::Manifest, what: &str) {
        use crate::gc_segments::MAX_SEGMENT_MARKS;
        for w in m.live.windows(2) {
            assert!(
                w[1].marks * 2 < w[0].marks || w[0].marks + w[1].marks > MAX_SEGMENT_MARKS,
                "{what}: {:?}",
                m.live
            );
        }
    }

    /// A replacing run's record: no segment over the cap unless alone, and
    /// no two neighbours that would fit in one.
    fn assert_compacted(m: &crate::gc_segments::Manifest) {
        use crate::gc_segments::MAX_SEGMENT_MARKS;
        assert!(!m.live.is_empty());
        for w in m.live.windows(2) {
            assert!(w[0].marks + w[1].marks > MAX_SEGMENT_MARKS, "{:?}", m.live);
        }
    }

    async fn manifest(r: &Repo) -> crate::gc_segments::Manifest {
        match crate::gc_segments::read_manifest(r).await.unwrap() {
            crate::gc_segments::ManifestRead::Read(m) => m,
            other => panic!("manifest: {other:?}"),
        }
    }

    /// Segment blobs in the store.
    async fn stored_segments(blobs: &MemoryBlobStore) -> HashSet<Hash> {
        let mut out = HashSet::new();
        for m in blobs.list_page(None, usize::MAX).await.unwrap() {
            let data = blobs.get(&m.hash).await.unwrap().unwrap();
            if crate::gc_segments::is_segment(&m.hash, &data) {
                out.insert(m.hash);
            }
        }
        out
    }

    /// The rows a `gc` from before segments leaves: one per referenced
    /// object and stored changeset.
    async fn write_legacy_rows(r: &Repo) -> u64 {
        let mut keys: Vec<Hash> = full_mark(r).await.into_iter().collect();
        keys.extend(all_ids(r).await.into_iter().map(|id| id.0));
        let rows: Vec<DerivedRow> = keys
            .iter()
            .map(|k| DerivedRow::new(GC_MARK, *k, Bytes::from_static(MARK_VALUE)))
            .collect();
        r.meta().put_derived_many(&rows).await.unwrap();
        keys.len() as u64
    }

    #[tokio::test]
    async fn marks_are_segments_merged_geometrically() {
        let (r, blobs) = setup();
        let mut ids = build_history(&r).await;
        age_all(&blobs).await;
        let t = now();
        for i in 0..12 {
            let path = format!("s/{i}/f.txt");
            let text = format!("{i}\n");
            let tip = commit(&r, &[*ids.last().unwrap()], &[(&path, Some(&text))]).await;
            ids.push(tip);
            let c = condemn(&r, &opts(1, false), &TestClock::at(t + i))
                .await
                .unwrap();
            let walked = if i == 0 { ids.len() } else { 1 };
            assert_eq!(
                (c.condemned, c.changesets_walked as usize),
                (0, walked),
                "{c:?}"
            );
            assert_marks_agree(&r, &format!("round {i}")).await;
            let m = manifest(&r).await;
            assert_eq!(c.mark_segments, m.live.len() as u64);
            assert!(!m.rows_retired);
            assert_capped_geometric(&m, &format!("round {i}"));
        }
        // No row is written any more.
        assert!(r
            .meta()
            .list_derived(GC_MARK, None, 1)
            .await
            .unwrap()
            .is_empty());
        let m = manifest(&r).await;
        assert!(!m.retired.is_empty());
        // Merged-away segments are collected like orphans, reported apart.
        let late = t + 3 * HOUR;
        let c = condemn(&r, &opts(1, false), &TestClock::at(late))
            .await
            .unwrap();
        assert_eq!(c.condemned, 0, "{c:?}");
        assert!(c.segments_condemned > 0, "{c:?}");
        let k = collect(&r, &opts(1, false), &TestClock::at(late + FENCE + 1))
            .await
            .unwrap();
        assert_eq!((k.deleted, k.segments_deleted), (0, c.segments_condemned));
        let m = manifest(&r).await;
        assert!(m.retired.is_empty(), "{m:?}");
        let live: HashSet<Hash> = m.live.iter().map(|s| s.hash).collect();
        assert_eq!(stored_segments(&blobs).await, live);
        assert_marks_agree(&r, "after collecting retired segments").await;
        for id in ids {
            r.list_files(id, "").await.unwrap();
        }
    }

    #[tokio::test]
    async fn legacy_rows_count_until_imported_and_retired() {
        let (r, blobs) = setup();
        let ids = build_history(&r).await;
        age_all(&blobs).await;
        let rows = write_legacy_rows(&r).await;
        let t = now();
        let e = crate::gc_segments::delete_mark_rows(&r, &mut |_| {})
            .await
            .unwrap_err();
        assert!(e.to_string().contains("not retired"), "{e}");
        let c = condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        assert_eq!((c.changesets_walked, c.condemned), (0, 0), "{c:?}");
        // A new commit is walked, and its segment rests on the rows.
        commit(&r, &[ids[6]], &[("d/e/n.txt", Some("n\n"))]).await;
        let c = condemn(&r, &opts(1, false), &TestClock::at(t + 1))
            .await
            .unwrap();
        assert_eq!((c.changesets_walked, c.condemned), (1, 0), "{c:?}");
        let before = manifest(&r).await;
        assert!(!before.rows_retired && !before.live.is_empty());
        assert_marks_agree(&r, "rows and segments").await;

        let rep = crate::gc_segments::import_mark_rows(&r).await.unwrap();
        assert_eq!((rep.imported, rep.already_retired), (rows, false));
        let m = manifest(&r).await;
        assert!(m.rows_retired);
        assert_eq!(m.live[0].marks, rows);
        assert_eq!(&m.live[1..], &before.live[..]);
        let again = crate::gc_segments::import_mark_rows(&r).await.unwrap();
        assert!(again.already_retired);

        let mut steps = 0;
        let deleted = crate::gc_segments::delete_mark_rows(&r, &mut |_| steps += 1)
            .await
            .unwrap();
        assert_eq!(deleted, rows);
        assert!(steps > 0);
        assert!(r
            .meta()
            .list_derived(GC_MARK, None, 1)
            .await
            .unwrap()
            .is_empty());
        let c = condemn(&r, &opts(1, false), &TestClock::at(t + 2))
            .await
            .unwrap();
        assert_eq!((c.changesets_walked, c.condemned), (0, 0), "{c:?}");
        assert_marks_agree(&r, "rows retired").await;
    }

    /// Rows written after the rows are retired (an older `gc` that ignored
    /// the lease) are ignored, never trusted.
    #[tokio::test]
    async fn retired_rows_are_ignored() {
        let (r, blobs) = setup();
        let ids = build_history(&r).await;
        age_all(&blobs).await;
        crate::gc_segments::import_mark_rows(&r).await.unwrap();
        assert!(manifest(&r).await.rows_retired);
        write_legacy_rows(&r).await;
        let c = condemn(&r, &opts(1, false), &TestClock::at(now()))
            .await
            .unwrap();
        assert_eq!(c.changesets_walked as usize, ids.len());
        assert_eq!(c.marked_earlier, 0);
    }

    #[tokio::test]
    async fn a_lost_or_damaged_segment_only_means_more_walking() {
        let (r, blobs) = setup();
        let mut ids = build_history(&r).await;
        age_all(&blobs).await;
        let t = now();
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        for i in 0..3 {
            let path = format!("x{i}/y.txt");
            ids.push(commit(&r, &[ids[6]], &[(&path, Some("y\n"))]).await);
            condemn(&r, &opts(1, false), &TestClock::at(t + 1 + i))
                .await
                .unwrap();
        }
        let before = read_everything(&r).await;
        let m = manifest(&r).await;
        assert!(m.live.len() >= 2, "{m:?}");
        // Damage the newest, then lose the oldest: each ends the prefix a
        // run trusts there.
        let newest = m.live.last().unwrap().hash;
        blobs.delete(&newest).await.unwrap();
        blobs
            .put_with_hash(newest, Bytes::from_static(b"\x01not a segment"))
            .await
            .unwrap();
        let c = condemn(&r, &opts(1, false), &TestClock::at(t + 10))
            .await
            .unwrap();
        assert!(c.changesets_walked > 0, "{c:?}");
        assert_eq!(c.condemned, 0, "{c:?}");
        assert!(!manifest(&r).await.live.iter().any(|s| s.hash == newest));
        assert_marks_agree(&r, "damaged newest").await;

        let oldest = manifest(&r).await.live[0].hash;
        blobs.delete(&oldest).await.unwrap();
        let c = condemn(&r, &opts(1, false), &TestClock::at(t + 20))
            .await
            .unwrap();
        assert_eq!(c.changesets_walked as usize, ids.len(), "{c:?}");
        assert_eq!(c.condemned, 0, "{c:?}");
        let k = collect(&r, &opts(1, false), &TestClock::at(t + 30 + FENCE))
            .await
            .unwrap();
        assert_eq!(k.deleted, 0, "{k:?}");
        assert_eq!(read_everything(&r).await, before);
        assert_marks_agree(&r, "lost oldest").await;
    }

    /// A manifest that does not decode says nothing, not even whether the
    /// rows were retired: the run walks everything, ignores the rows, and
    /// replaces it.
    #[tokio::test]
    async fn a_damaged_manifest_is_replaced_by_a_full_walk() {
        let (r, blobs) = setup();
        let ids = build_history(&r).await;
        age_all(&blobs).await;
        write_legacy_rows(&r).await;
        r.meta()
            .put_derived(
                crate::gc_segments::GC_MARK_SEGMENTS,
                &crate::gc_segments::MANIFEST_KEY,
                Bytes::from_static(b"junk"),
            )
            .await
            .unwrap();
        let c = condemn(&r, &opts(1, false), &TestClock::at(now()))
            .await
            .unwrap();
        assert_eq!(c.changesets_walked as usize, ids.len());
        assert_eq!((c.marked_earlier, c.condemned), (0, 0));
        let m = manifest(&r).await;
        assert!(m.rows_retired);
        assert_compacted(&m);
        assert_marks_agree(&r, "replaced manifest").await;
    }

    /// `gc --full` replaces the record with segments of its own, closed
    /// without the rows; what it replaced is retired.
    #[tokio::test]
    async fn a_full_mark_replaces_the_record() {
        let (r, blobs) = setup();
        let ids = build_history(&r).await;
        age_all(&blobs).await;
        let t = now();
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        commit(&r, &[ids[6]], &[("late.txt", Some("late\n"))]).await;
        condemn(&r, &opts(1, false), &TestClock::at(t + 1))
            .await
            .unwrap();
        let old = manifest(&r).await;
        let f = condemn_with(&r, &opts(1, false), Mark::Full, &TestClock::at(t + 2))
            .await
            .unwrap();
        assert_eq!(f.condemned, 0);
        let m = manifest(&r).await;
        assert!(m.rows_retired);
        assert_compacted(&m);
        let total: u64 = m.live.iter().map(|s| s.marks).sum();
        assert_eq!(total as usize, f.marked as usize + ids.len() + 1);
        for s in &old.live {
            assert!(m.retired.contains(&s.hash), "{s:?} not retired");
        }
        assert_marks_agree(&r, "after full").await;
    }

    /// An older `gc` does not know segments and may condemn a live one; the
    /// next collect keeps it and rescues it.
    #[tokio::test]
    async fn a_live_segment_condemned_by_an_older_gc_is_rescued() {
        let (r, blobs) = setup();
        build_history(&r).await;
        age_all(&blobs).await;
        let t = now();
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        let live = manifest(&r).await.live;
        for s in &live {
            r.meta()
                .put_derived(BLOB_CONDEMNED, &s.hash, time_value(t))
                .await
                .unwrap();
        }
        let k = collect(&r, &opts(1, false), &TestClock::at(t + FENCE + 1))
            .await
            .unwrap();
        assert_eq!((k.deleted, k.segments_deleted), (0, 0), "{k:?}");
        for s in &live {
            assert!(blobs.contains(&s.hash).await.unwrap());
            assert!(r
                .meta()
                .get_derived(BLOB_RESCUE, &s.hash)
                .await
                .unwrap()
                .is_some());
        }
        assert_marks_agree(&r, "rescued segments").await;
    }

    /// The closure oracle itself must fail on a record that is not closed,
    /// or every test that relies on it proves nothing.
    #[tokio::test]
    async fn the_closure_oracle_rejects_a_record_that_is_not_closed() {
        use crate::gc_segments::{encode_segment, Manifest, SegmentRef};
        let (r, blobs) = setup();
        let ids = build_history(&r).await;
        let tip = *ids.last().unwrap();
        let mut closure: Vec<Hash> = full_mark(&r).await.into_iter().collect();
        closure.sort_unstable();
        let put_record = |segments: Vec<Vec<Hash>>| {
            let (r, blobs) = (r.clone(), blobs.clone());
            async move {
                let mut live = Vec::new();
                for (i, mut hs) in segments.into_iter().enumerate() {
                    hs.sort_unstable();
                    hs.dedup();
                    let (hash, data) = encode_segment(&hs, i as u64);
                    blobs.put_with_hash(hash, data).await.unwrap();
                    live.push(SegmentRef {
                        hash,
                        marks: hs.len() as u64,
                    });
                }
                let m = Manifest {
                    live,
                    rows_retired: true,
                    retired: Vec::new(),
                };
                r.meta()
                    .put_derived(
                        crate::gc_segments::GC_MARK_SEGMENTS,
                        &crate::gc_segments::MANIFEST_KEY,
                        m.encode(),
                    )
                    .await
                    .unwrap();
            }
        };
        // The tip changeset marked without anything below it.
        put_record(vec![vec![tip.0]]).await;
        let e = check_mark_closure(&r).await.unwrap_err();
        assert!(e.contains(&tip.0.to_string()), "{e}");
        // Its closure published after it: the first prefix is not closed.
        put_record(vec![vec![tip.0], closure.clone()]).await;
        let e = check_mark_closure(&r).await.unwrap_err();
        assert!(e.contains("first 1 of 2"), "{e}");
        // A tree node marked without one of its entries.
        let root = r.root_trees(&[tip]).await.unwrap()[0];
        let node = r.read_tree(root).await.unwrap();
        let child = match node.entries.values().next().unwrap() {
            TreeEntry::File { content, .. } => *content,
            TreeEntry::Dir { tree } => *tree,
        };
        let without: Vec<Hash> = closure.iter().copied().filter(|h| *h != child).collect();
        put_record(vec![without]).await;
        let e = check_mark_closure(&r).await.unwrap_err();
        assert!(e.contains(&child.to_string()), "{e}");
        // Control: the closure first, then the tip, is closed.
        put_record(vec![closure, vec![tip.0]]).await;
        check_mark_closure(&r).await.unwrap();
    }

    /// A run that trusted the `gc-mark-v1` rows when it loaded and then
    /// outlived its lease while `gc --retire-mark-rows` imported and deleted
    /// them must not read the missing rows as "not referenced": its row
    /// reads recheck the manifest and fail with `Conflict`.
    #[tokio::test]
    async fn a_stale_run_does_not_trust_rows_deleted_under_it() {
        let (r, blobs) = setup();
        build_history(&r).await;
        age_all(&blobs).await;
        write_legacy_rows(&r).await;
        let referenced: Vec<Hash> = full_mark(&r).await.into_iter().collect();
        let mut stats = MarkStats::default();
        let marked = mark(&r, Mark::Incremental, true, &mut stats, &[], &None)
            .await
            .unwrap();
        assert!(marked.record.rows);
        assert!(marked.walked.is_empty(), "the rows cover everything");
        let (got, _) = marked.which(&r, &referenced).await.unwrap();
        assert!(got.iter().all(|m| *m));

        crate::gc_segments::import_mark_rows(&r).await.unwrap();
        crate::gc_segments::delete_mark_rows(&r, &mut |_| {})
            .await
            .unwrap();
        let e = marked.which(&r, &referenced).await.unwrap_err();
        assert!(matches!(e, Error::Conflict(_)), "{e}");
        let e = marked.record.recheck(&r).await.unwrap_err();
        assert!(matches!(e, Error::Conflict(_)), "{e}");
        // A dry run deletes nothing and is not checked.
        let mut stats = MarkStats::default();
        let dry = mark(&r, Mark::Incremental, false, &mut stats, &[], &None)
            .await
            .unwrap();
        r.meta()
            .put_derived(
                crate::gc_segments::GC_MARK_SEGMENTS,
                &crate::gc_segments::MANIFEST_KEY,
                crate::gc_segments::Manifest::default().encode(),
            )
            .await
            .unwrap();
        dry.record.recheck(&r).await.unwrap();
    }

    /// A run that loaded the record and then outlived its lease cannot
    /// overwrite what `gc --retire-mark-rows` wrote meanwhile: every
    /// manifest write swaps from the bytes its writer read (ADR 0103
    /// section 8). Without that, the stale write would drop the imported
    /// segment and count rows that are deleted, and the next collect would
    /// delete live objects.
    #[tokio::test]
    async fn a_stale_mark_record_cannot_overwrite_an_import() {
        let (r, blobs) = setup();
        let ids = build_history(&r).await;
        age_all(&blobs).await;
        write_legacy_rows(&r).await;
        let t = now();
        commit(&r, &[ids[6]], &[("d/e/n.txt", Some("n\n"))]).await;
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        let before = read_everything(&r).await;
        assert!(!manifest(&r).await.rows_retired);
        // Two runs load the record, an incremental one and a full one, and
        // stall past their leases.
        let mut stale = MarkRecord::load(&r, true, true).await.unwrap();
        let mut stale_full = MarkRecord::load(&r, false, true).await.unwrap();
        assert!(stale.rows);
        let new_tip = commit(&r, &[ids[6]], &[("late.txt", Some("late\n"))]).await;
        stale_full
            .publish(&r, &None, vec![new_tip.0])
            .await
            .unwrap();

        crate::gc_segments::import_mark_rows(&r).await.unwrap();
        let imported = manifest(&r).await;
        assert!(imported.rows_retired);

        let e = stale.publish(&r, &None, vec![new_tip.0]).await.unwrap_err();
        assert!(matches!(e, Error::Conflict(_)), "{e}");
        let e = stale_full.finish(&r, &None).await.unwrap_err();
        assert!(matches!(e, Error::Conflict(_)), "{e}");
        assert_eq!(manifest(&r).await, imported);

        crate::gc_segments::delete_mark_rows(&r, &mut |_| {})
            .await
            .unwrap();
        // A stale writer of the forgotten-segment list loses too.
        let kind = crate::gc_segments::GC_MARK_SEGMENTS;
        let key = crate::gc_segments::MANIFEST_KEY;
        let with_retired = crate::gc_segments::Manifest {
            retired: vec![Hash::of_blob(b"retired")],
            ..imported.clone()
        };
        r.meta()
            .put_derived(kind, &key, with_retired.encode())
            .await
            .unwrap();
        let mut stale = MarkRecord::load(&r, true, true).await.unwrap();
        r.meta()
            .put_derived(kind, &key, imported.encode())
            .await
            .unwrap();
        let e = stale.prune_retired(&r, &None, |_| false).await.unwrap_err();
        assert!(matches!(e, Error::Conflict(_)), "{e}");
        assert_eq!(manifest(&r).await, imported);
        let k = collect(&r, &opts(1, false), &TestClock::at(t + 10 + FENCE))
            .await
            .unwrap();
        assert_eq!(k.deleted, 0, "{k:?}");
        let c = condemn(&r, &opts(1, false), &TestClock::at(t + 20))
            .await
            .unwrap();
        assert_eq!(c.condemned, 0, "{c:?}");
        let mut now_everything = read_everything(&r).await;
        now_everything.retain(|(id, _, _)| *id != new_tip);
        assert_eq!(now_everything, before);
        assert_marks_agree(&r, "after the stale writers").await;
    }

    /// `gc --full` names its checkpoint segments only at its end: killed
    /// anywhere before, it leaves the old record exactly as it was, and
    /// its segments are orphans collected like any.
    #[tokio::test]
    async fn a_full_mark_killed_between_checkpoints_leaves_the_old_record() {
        use leep_testkit::{FaultPlan, FaultyBlobStore, FaultyMetaStore};
        let (r, blobs) = setup();
        let ids = build_history(&r).await;
        age_all(&blobs).await;
        let t = now();
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        commit(&r, &[ids[6]], &[("late.txt", Some("late\n"))]).await;
        condemn(&r, &opts(1, false), &TestClock::at(t + 1))
            .await
            .unwrap();
        let before = read_everything(&r).await;
        let key = crate::gc_segments::MANIFEST_KEY;
        let kind = crate::gc_segments::GC_MARK_SEGMENTS;
        let old = r.meta().get_derived(kind, &key).await.unwrap().unwrap();
        let old_m = manifest(&r).await;
        let known: HashSet<Hash> = old_m
            .live
            .iter()
            .map(|s| s.hash)
            .chain(old_m.retired.iter().copied())
            .collect();
        // Yields between store calls, so the run can be killed between them.
        let plan = FaultPlan::new(7);
        plan.jitter(2);
        let killable = Repo::new(
            Arc::new(FaultyBlobStore::new(blobs.clone(), plan.clone())),
            Arc::new(FaultyMetaStore::new(r.meta().clone(), plan.clone())),
        );
        let (mut killed, mut orphans) = (0, 0);
        let (full_opts, clock) = (opts(1, false), TestClock::at(t + 2));
        for kill in 0..10_000 {
            let run = condemn_with(&killable, &full_opts, Mark::Full, &clock);
            if let Some(done) = leep_testkit::cancel_after_polls(run, kill).await {
                done.unwrap();
                break;
            }
            let now = r.meta().get_derived(kind, &key).await.unwrap().unwrap();
            if now != old {
                // Killed after its manifest swap: the full record is whole.
                let m = manifest(&r).await;
                assert!(m.rows_retired);
                assert_compacted(&m);
                break;
            }
            killed += 1;
            let extra = stored_segments(&blobs)
                .await
                .into_iter()
                .filter(|h| !known.contains(h))
                .count();
            orphans = orphans.max(extra);
            check_mark_closure(&r).await.unwrap();
        }
        assert!(killed > 5, "{killed}");
        assert!(
            orphans > 0,
            "no checkpoint segment was written before a kill"
        );
        let m = manifest(&r).await;
        assert!(m.rows_retired);
        assert_compacted(&m);
        // The orphaned checkpoints are condemned and deleted like any
        // orphan; the live record and the history stay.
        let late = t + 3 * HOUR;
        condemn(&r, &opts(1, false), &TestClock::at(late))
            .await
            .unwrap();
        collect(&r, &opts(1, false), &TestClock::at(late + FENCE + 1))
            .await
            .unwrap();
        condemn(&r, &opts(1, false), &TestClock::at(late + 2 * HOUR))
            .await
            .unwrap();
        collect(
            &r,
            &opts(1, false),
            &TestClock::at(late + 2 * HOUR + FENCE + 1),
        )
        .await
        .unwrap();
        let live: HashSet<Hash> = manifest(&r).await.live.iter().map(|s| s.hash).collect();
        assert_eq!(stored_segments(&blobs).await, live);
        assert_eq!(read_everything(&r).await, before);
        assert_marks_agree(&r, "after the killed full runs").await;
    }

    /// Retiring the rows killed anywhere: in the import, between the import
    /// and the delete (where the server records the store feature), and in
    /// the delete. The record stays closed throughout, a later GC cycle
    /// keeps the whole history, and running the retirement again finishes
    /// it.
    #[tokio::test]
    async fn retiring_the_rows_killed_anywhere_keeps_the_record_closed() {
        use leep_testkit::{FaultPlan, FaultyBlobStore, FaultyMetaStore};
        let mut kills = (0, 0);
        for kill in 0..200 {
            let (r, blobs) = setup();
            let ids = build_history(&r).await;
            age_all(&blobs).await;
            let rows = write_legacy_rows(&r).await;
            let t = now();
            commit(&r, &[ids[6]], &[("d/e/n.txt", Some("n\n"))]).await;
            condemn(&r, &opts(1, false), &TestClock::at(t))
                .await
                .unwrap();
            let before = read_everything(&r).await;
            let plan = FaultPlan::new(kill as u64);
            plan.jitter(2);
            let killable = Repo::new(
                Arc::new(FaultyBlobStore::new(blobs.clone(), plan.clone())),
                Arc::new(FaultyMetaStore::new(r.meta().clone(), plan.clone())),
            );
            let what = format!("kill {kill}");
            let imported = leep_testkit::cancel_after_polls(
                crate::gc_segments::import_mark_rows(&killable),
                kill,
            )
            .await
            .map(|r| r.unwrap());
            check_mark_closure(&r)
                .await
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            if imported.is_none() {
                kills.0 += 1;
                assert!(!manifest(&r).await.rows_retired, "{what}");
            } else {
                let deleted = leep_testkit::cancel_after_polls(
                    crate::gc_segments::delete_mark_rows(&killable, &mut |_| {}),
                    kill / 3,
                )
                .await;
                if deleted.is_none() {
                    kills.1 += 1;
                }
                check_mark_closure(&r)
                    .await
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
            }
            // A GC cycle on what was left keeps the whole history.
            condemn(&r, &opts(1, false), &TestClock::at(t + 10))
                .await
                .unwrap();
            let k = collect(&r, &opts(1, false), &TestClock::at(t + 20 + FENCE))
                .await
                .unwrap();
            assert_eq!(k.deleted, 0, "{what}: {k:?}");
            assert_eq!(read_everything(&r).await, before, "{what}");
            assert_marks_agree(&r, &what).await;
            // Running it again finishes the retirement.
            let again = crate::gc_segments::import_mark_rows(&r).await.unwrap();
            assert_eq!(again.already_retired, imported.is_some(), "{what}");
            if !again.already_retired {
                assert_eq!(again.imported, rows, "{what}");
            }
            crate::gc_segments::delete_mark_rows(&r, &mut |_| {})
                .await
                .unwrap();
            assert!(r
                .meta()
                .list_derived(GC_MARK, None, 1)
                .await
                .unwrap()
                .is_empty());
            assert_marks_agree(&r, &format!("{what}, retired")).await;
            if imported.is_some() && kill > 60 {
                break;
            }
        }
        assert!(kills.0 > 3 && kills.1 > 3, "{kills:?}");
    }

    /// A blob store that reports some blobs as damaged, or fails to read
    /// them as if the connection dropped.
    struct FailingReads {
        inner: Arc<MemoryBlobStore>,
        bad: std::sync::Mutex<Vec<(Hash, Error)>>,
    }

    #[async_trait]
    impl BlobStore for FailingReads {
        async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
            self.inner.put_with_hash(hash, data).await
        }
        async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
            let bad = self
                .bad
                .lock()
                .unwrap()
                .iter()
                .find(|(h, _)| h == hash)
                .map(|(_, e)| match e {
                    Error::Storage(m) => Error::Storage(m.clone()),
                    Error::NotFound(m) => Error::NotFound(m.clone()),
                    _ => Error::Other("unexpected".into()),
                });
            match bad {
                Some(e) => Err(e),
                None => self.inner.get(hash).await,
            }
        }
        async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
            self.inner.list_page(after, limit).await
        }
        async fn delete(&self, hash: &Hash) -> Result<()> {
            self.inner.delete(hash).await
        }
    }

    /// A segment the store reports corrupt (a packed copy failing its
    /// checksum) ends the trusted prefix like one that does not decode,
    /// instead of failing every run until `gc --full`; any other read error,
    /// even one worded "missing", still aborts the run and keeps the record.
    #[tokio::test]
    async fn a_segment_the_store_reports_corrupt_ends_the_trusted_prefix() {
        let blobs = Arc::new(MemoryBlobStore::new());
        let failing = Arc::new(FailingReads {
            inner: blobs.clone(),
            bad: Default::default(),
        });
        let r = Repo::new(failing.clone(), Arc::new(MemoryMetaStore::new()));
        let mut ids = build_history(&r).await;
        age_all(&blobs).await;
        let t = now();
        condemn(&r, &opts(1, false), &TestClock::at(t))
            .await
            .unwrap();
        for i in 0..3 {
            let path = format!("x{i}/y.txt");
            ids.push(commit(&r, &[ids[6]], &[(&path, Some("y\n"))]).await);
            condemn(&r, &opts(1, false), &TestClock::at(t + 1 + i))
                .await
                .unwrap();
        }
        let before = read_everything(&r).await;
        let m = manifest(&r).await;
        assert!(m.live.len() >= 2, "{m:?}");
        let newest = m.live.last().unwrap().hash;

        failing
            .bad
            .lock()
            .unwrap()
            .push((newest, Error::Storage("connection reset by peer".into())));
        let e = condemn(&r, &opts(1, false), &TestClock::at(t + 10))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("connection reset"), "{e}");
        assert_eq!(manifest(&r).await, m, "a transient error keeps the record");
        // Errors `verify` files as damage but that a repack caught mid-swap
        // can also give: not definite corruption, so they abort too rather
        // than retire the manifest's tail for good.
        for e in [
            Error::Storage(format!(
                "pack holding {newest} is listed but its .pack is missing"
            )),
            Error::NotFound(format!("blob {newest}")),
        ] {
            let msg = e.to_string();
            failing.bad.lock().unwrap()[0].1 = e;
            let e = condemn(&r, &opts(1, false), &TestClock::at(t + 10))
                .await
                .unwrap_err();
            assert_eq!(e.to_string(), msg);
            assert_eq!(manifest(&r).await, m, "{msg}: the record is kept");
        }

        failing.bad.lock().unwrap()[0].1 = Error::Storage(format!(
            "corrupt packed object {newest} in pack p: checksum mismatch"
        ));
        let c = condemn(&r, &opts(1, false), &TestClock::at(t + 20))
            .await
            .unwrap();
        assert!(c.changesets_walked > 0, "{c:?}");
        assert_eq!(c.condemned, 0, "{c:?}");
        let after = manifest(&r).await;
        assert!(!after.live.iter().any(|s| s.hash == newest), "{after:?}");
        assert!(after.retired.contains(&newest));
        failing.bad.lock().unwrap().clear();
        let k = collect(&r, &opts(1, false), &TestClock::at(t + 30 + FENCE))
            .await
            .unwrap();
        assert_eq!(k.deleted, 0, "{k:?}");
        assert_eq!(read_everything(&r).await, before);
        assert_marks_agree(&r, "after a corrupt segment").await;
    }

    /// Merges stop at the cap, so a long-lived store keeps several capped
    /// segments rather than one that every merge rewrites whole.
    #[tokio::test]
    async fn merges_stop_at_the_segment_cap() {
        use crate::gc_segments::MAX_SEGMENT_MARKS;
        let (r, blobs) = setup();
        let mut ids = build_history(&r).await;
        age_all(&blobs).await;
        let t = now();
        for i in 0..30 {
            let path = format!("cap/{i}/f.txt");
            let text = format!("cap {i}\n");
            ids.push(commit(&r, &[*ids.last().unwrap()], &[(&path, Some(&text))]).await);
            condemn(&r, &opts(1, false), &TestClock::at(t + i))
                .await
                .unwrap();
            let m = manifest(&r).await;
            assert_capped_geometric(&m, &format!("round {i}"));
            for s in &m.live {
                assert!(s.marks <= MAX_SEGMENT_MARKS, "round {i}: {:?}", m.live);
            }
        }
        let m = manifest(&r).await;
        let total: u64 = m.live.iter().map(|s| s.marks).sum();
        assert!(total > 3 * MAX_SEGMENT_MARKS, "{total}");
        assert!(m.live.len() >= 3, "{:?}", m.live);
        assert_marks_agree(&r, "capped").await;
        let f = condemn_with(&r, &opts(1, false), Mark::Full, &TestClock::at(t + 100))
            .await
            .unwrap();
        assert_eq!(f.condemned, 0);
        let m = manifest(&r).await;
        assert_compacted(&m);
        assert!(m.live.len() >= 3, "{:?}", m.live);
        for s in &m.live {
            assert!(s.marks <= MAX_SEGMENT_MARKS, "{:?}", m.live);
        }
        assert_marks_agree(&r, "capped full").await;
    }

    #[tokio::test]
    async fn a_damaged_row_still_reads_as_a_mark() {
        let (r, blobs) = setup();
        let id = commit(&r, &[], &[("d/a.txt", Some("a\n"))]).await;
        condemn(&r, &opts(1, false), &TestClock::at(now()))
            .await
            .unwrap();
        let root = r.root_tree(id).await.unwrap();
        // A damaged changeset row and root row: only marks are written, so
        // they are still marks, and the next run trusts them.
        for key in [id.0, root] {
            r.meta()
                .put_derived(GC_MARK, &key, Bytes::from_static(&[7]))
                .await
                .unwrap();
        }
        // Golden bytes: changing them would orphan every recorded mark.
        assert_eq!(MARK_VALUE, [1u8]);
        assert!(decode_mark(&[7]).is_err() && decode_mark(MARK_VALUE).is_ok());
        let stats = assert_marks_agree(&r, "damaged rows").await;
        assert_eq!(stats.changesets_walked, 0);
        assert_eq!(objects(&blobs).await, 3);
        assert!(crate::integrity::kinds::check_droppable(GC_MARK).is_err());
    }

    /// Random histories with branches, merges, failed commits, orphans, and
    /// refs and tags moving forwards, backwards, deleted and recreated, with
    /// incremental condemns and collects in between: after every step the
    /// incremental mark agrees with a full mark on every object, a dry run
    /// of each would condemn the same, and nothing referenced is ever lost.
    #[tokio::test]
    async fn incremental_mark_matches_full_mark_on_random_histories() {
        for seed in crate::fault_tests::seeds() {
            random_history_gc(seed).await;
        }
    }

    async fn random_history_gc(seed: u64) {
        let (r, blobs) = setup();
        let mut rng = leep_testkit::Rng::new(seed);
        let mut ids: Vec<ChangesetId> = Vec::new();
        let paths = [
            "a.txt",
            "d/x.txt",
            "d/e/y.txt",
            "d/e/f/z.txt",
            "g/h.txt",
            "g/i/j.txt",
        ];
        let body = |rng: &mut leep_testkit::Rng| format!("body {}\n", rng.below(12));
        let mut t = now() + 1000;
        for step in 0..40 {
            match rng.below(10) {
                0..=3 => {
                    let parent =
                        (!ids.is_empty() && rng.below(6) > 0).then(|| ids[rng.below(ids.len())]);
                    let mut changes = BTreeMap::new();
                    for _ in 0..rng.below(3) + 1 {
                        let p = paths[rng.below(paths.len())];
                        let ch = if rng.below(4) == 0 {
                            FileChange::Delete
                        } else {
                            let b = body(&mut rng);
                            FileChange::Modify {
                                content: r.put_blob(Bytes::from(b.clone())).await.unwrap(),
                                kind: FileKind::Regular,
                                size: b.len() as u64,
                            }
                        };
                        changes.insert(rp(p), ch);
                    }
                    let cs = Changeset {
                        parents: parent.into_iter().collect(),
                        author: "t".into(),
                        timestamp: step,
                        message: format!("s{seed} {step}"),
                        changes,
                        extra: BTreeMap::new(),
                    };
                    // Deletes of absent paths and condemned blobs fail, leaving
                    // their uploads and tree nodes as garbage.
                    if let Ok(id) = r.create_changeset(cs).await {
                        ids.push(id);
                    }
                }
                4 if ids.len() >= 2 => {
                    let (a, b) = (ids[rng.below(ids.len())], ids[rng.below(ids.len())]);
                    if let Ok(MergeResponse::Merged { id }) = r
                        .merge(MergeRequest {
                            parents: [a, b],
                            message: "merge".into(),
                            authorship: Authorship {
                                author: "m".into(),
                                timestamp: Some(5),
                            },
                            extra: BTreeMap::new(),
                        })
                        .await
                    {
                        ids.push(id);
                    }
                }
                5 => {
                    // Orphans: an upload never committed, and a tree node no
                    // changeset reaches.
                    let b = format!("orphan {seed} {step}");
                    let h = r.blobs().put(Bytes::from(b.clone())).await.unwrap();
                    let node = TreeNode {
                        entries: BTreeMap::from([(
                            "o".to_string(),
                            TreeEntry::File {
                                content: h,
                                kind: FileKind::Regular,
                                size: b.len() as u64,
                            },
                        )]),
                    };
                    r.blobs()
                        .put_with_hash(node.hash(), Bytes::from(node.encode()))
                        .await
                        .unwrap();
                }
                6 if !ids.is_empty() => {
                    // Refs and tags: create, move anywhere (forwards or
                    // backwards), delete, recreate. Always through cas_ref.
                    let name = ["main", "dev", "tags/v1", "tags/v2"][rng.below(4)];
                    let cur = r.meta().get_ref(name).await.unwrap();
                    let new = (rng.below(4) > 0).then(|| ids[rng.below(ids.len())]);
                    r.meta().cas_ref(name, cur, new).await.unwrap();
                }
                7 => {
                    age_all(&blobs).await;
                    condemn(&r, &opts(1, false), &TestClock::at(t))
                        .await
                        .unwrap();
                }
                8 => {
                    t += FENCE;
                    collect(&r, &opts(1, false), &TestClock::at(t))
                        .await
                        .unwrap();
                }
                _ => {
                    // Both marks, as dry runs, condemn the same.
                    age_all(&blobs).await;
                    let clock = TestClock::at(t);
                    let inc = condemn(&r, &opts(1, true), &clock).await.unwrap();
                    let full = condemn_with(&r, &opts(1, true), Mark::Full, &clock)
                        .await
                        .unwrap();
                    assert_eq!(
                        (inc.condemned, inc.already_condemned, inc.kept_by_claim),
                        (full.condemned, full.already_condemned, full.kept_by_claim),
                        "seed {seed} step {step}"
                    );
                }
            }
            t += 1;
            assert_marks_agree(&r, &format!("seed {seed} step {step}")).await;
        }
        // Everything stored is still readable after a last full cycle.
        age_all(&blobs).await;
        let before = read_everything(&r).await;
        gc_at(&r, 1, false, t + 10).await;
        assert_eq!(read_everything(&r).await, before, "seed {seed}");
    }

    /// Every fence, existence and claim access of one `missing_blobs` call,
    /// numbered in the order they happened.
    #[derive(Default)]
    struct Log {
        next: std::sync::atomic::AtomicU64,
        /// (hash, what, seq): "fence" when a fence read returned, "exists" and
        /// "exists_done" when an existence check started and returned,
        /// "claim" when a claim write started.
        events: Mutex<Vec<(Hash, &'static str, u64)>>,
        /// Fail the batched condemnation read containing this hash.
        fail_batch_with: Mutex<Option<Hash>>,
    }

    impl Log {
        fn record(&self, keys: &[Hash], what: &'static str) {
            let seq = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut e = self.events.lock().unwrap();
            e.extend(keys.iter().map(|k| (*k, what, seq)));
        }
    }

    struct LoggedBlobs {
        inner: MemoryBlobStore,
        log: Arc<Log>,
    }

    #[async_trait]
    impl BlobStore for LoggedBlobs {
        async fn put_with_hash(&self, hash: Hash, data: Bytes) -> Result<()> {
            self.inner.put_with_hash(hash, data).await
        }
        async fn get(&self, hash: &Hash) -> Result<Option<Bytes>> {
            self.inner.get(hash).await
        }
        async fn contains(&self, hash: &Hash) -> Result<bool> {
            self.log.record(&[*hash], "exists");
            tokio::task::yield_now().await;
            let r = self.inner.contains(hash).await;
            self.log.record(&[*hash], "exists_done");
            r
        }
        async fn contains_many(&self, hashes: &[Hash]) -> Result<Vec<bool>> {
            self.log.record(hashes, "exists");
            let r = self.inner.contains_many(hashes).await;
            self.log.record(hashes, "exists_done");
            r
        }
        async fn list_page(&self, after: Option<Hash>, limit: usize) -> Result<Vec<BlobMeta>> {
            self.inner.list_page(after, limit).await
        }
        async fn delete(&self, hash: &Hash) -> Result<()> {
            self.inner.delete(hash).await
        }
    }

    struct LoggedMeta {
        inner: MemoryMetaStore,
        log: Arc<Log>,
    }

    fn fence_kind(kind: &str) -> bool {
        kind == BLOB_CONDEMNED || kind == BLOB_RESCUE || kind == BLOB_DOOM
    }

    #[async_trait]
    impl MetaStore for LoggedMeta {
        async fn put_changeset(&self, cs: &Changeset) -> Result<ChangesetId> {
            self.inner.put_changeset(cs).await
        }
        async fn get_changeset(&self, id: &ChangesetId) -> Result<Option<Changeset>> {
            self.inner.get_changeset(id).await
        }
        async fn list_changesets(
            &self,
            after: Option<ChangesetId>,
            limit: usize,
        ) -> Result<Vec<ChangesetId>> {
            self.inner.list_changesets(after, limit).await
        }
        async fn get_ref(&self, name: &str) -> Result<Option<ChangesetId>> {
            self.inner.get_ref(name).await
        }
        async fn cas_ref_logged(
            &self,
            name: &str,
            expected: Option<ChangesetId>,
            new: Option<ChangesetId>,
            ctx: &leep_core::RefUpdateContext,
        ) -> Result<bool> {
            self.inner.cas_ref_logged(name, expected, new, ctx).await
        }
        async fn find_lands(
            &self,
            name: &str,
            ids: &[leep_core::LandId],
        ) -> Result<Vec<Option<leep_core::LandRecord>>> {
            self.inner.find_lands(name, ids).await
        }

        async fn ref_log(
            &self,
            name: Option<&str>,
            before_seq: Option<u64>,
            limit: usize,
        ) -> Result<Vec<leep_core::RefLogEntry>> {
            self.inner.ref_log(name, before_seq, limit).await
        }
        async fn list_refs(&self) -> Result<BTreeMap<String, ChangesetId>> {
            self.inner.list_refs().await
        }
        async fn get_derived(&self, kind: &str, key: &Hash) -> Result<Option<Bytes>> {
            // Suspend so the concurrent single reads interleave.
            tokio::task::yield_now().await;
            let r = self.inner.get_derived(kind, key).await;
            if fence_kind(kind) {
                self.log.record(&[*key], "fence");
            }
            r
        }
        async fn get_derived_many(&self, kind: &str, keys: &[Hash]) -> Result<Vec<Option<Bytes>>> {
            let fail = *self.log.fail_batch_with.lock().unwrap();
            if kind == BLOB_CONDEMNED && fail.is_some_and(|f| keys.contains(&f)) {
                return Err(Error::Storage("injected".into()));
            }
            let r = self.inner.get_derived_many(kind, keys).await;
            if fence_kind(kind) {
                self.log.record(keys, "fence");
            }
            r
        }
        async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> Result<()> {
            if kind == BLOB_CLAIM {
                self.log.record(&[*key], "claim");
            }
            self.inner.put_derived(kind, key, value).await
        }
        async fn put_derived_many(&self, rows: &[DerivedRow]) -> Result<()> {
            for r in rows.iter().filter(|r| r.kind == BLOB_CLAIM) {
                self.log.record(&[r.key], "claim");
            }
            self.inner.put_derived_many(rows).await
        }

        async fn cas_derived(
            &self,
            kind: &str,
            key: &Hash,
            expected: Option<&[u8]>,
            new: Bytes,
        ) -> Result<bool> {
            self.inner.cas_derived(kind, key, expected, new).await
        }
    }

    /// `missing_blobs` checks hashes in batches and concurrently, but for each
    /// hash still reads its whole fence before its existence, and both before
    /// its claim (ADR 0012); its answers match what one-at-a-time checks
    /// give, with batched reads failing or not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn batched_missing_blobs_keeps_the_order_per_hash() {
        for fail in [false, true] {
            let log = Arc::new(Log::default());
            let r = Repo::new(
                Arc::new(LoggedBlobs {
                    inner: MemoryBlobStore::new(),
                    log: log.clone(),
                }),
                Arc::new(LoggedMeta {
                    inner: MemoryMetaStore::new(),
                    log: log.clone(),
                }),
            );
            let n = CONDEMNED_READ_CHUNK * 2 + 300;
            let mut hashes = Vec::with_capacity(n);
            let mut expect_missing = Vec::new();
            let t = now();
            for i in 0..n {
                let data = Bytes::from(format!("blob {i}"));
                let h = Hash::of_blob(&data);
                hashes.push(h);
                match i % 7 {
                    // Absent.
                    0 => expect_missing.push(h),
                    // Present and condemned.
                    1 => {
                        r.blobs().put(data).await.unwrap();
                        r.meta()
                            .put_derived(BLOB_CONDEMNED, &h, time_value(t))
                            .await
                            .unwrap();
                        expect_missing.push(h);
                    }
                    // Present, condemned, then rescued.
                    2 => {
                        r.blobs().put(data).await.unwrap();
                        r.meta()
                            .put_derived(BLOB_CONDEMNED, &h, time_value(t))
                            .await
                            .unwrap();
                        r.meta()
                            .put_derived(BLOB_RESCUE, &h, time_value(t))
                            .await
                            .unwrap();
                    }
                    // Present, with a delete announced.
                    3 => {
                        r.blobs().put(data).await.unwrap();
                        for (kind, v) in [
                            (BLOB_CONDEMNED, time_value(t)),
                            (BLOB_RESCUE, time_value(t)),
                            (BLOB_DOOM, doom_value(t + 1, Doom::Deleting)),
                        ] {
                            r.meta().put_derived(kind, &h, v).await.unwrap();
                        }
                        r.meta()
                            .put_derived(BLOB_CONDEMNED, &h, time_value(t + 1))
                            .await
                            .unwrap();
                        expect_missing.push(h);
                    }
                    // Present.
                    _ => {
                        r.blobs().put(data).await.unwrap();
                    }
                }
            }
            if fail {
                *log.fail_batch_with.lock().unwrap() = Some(hashes[CONDEMNED_READ_CHUNK + 5]);
            }
            log.events.lock().unwrap().clear();
            let missing = r.missing_blobs(&hashes).await.unwrap();
            assert_eq!(missing, expect_missing, "fail={fail}");

            let events = log.events.lock().unwrap();
            let mut by_hash: std::collections::HashMap<Hash, Vec<(&str, u64)>> =
                std::collections::HashMap::new();
            for (h, what, seq) in events.iter() {
                by_hash.entry(*h).or_default().push((what, *seq));
            }
            let missing: HashSet<Hash> = missing.into_iter().collect();
            for h in &hashes {
                let ev = &by_hash[h];
                let last = |w: &str| ev.iter().filter(|e| e.0 == w).map(|e| e.1).max();
                let first = |w: &str| ev.iter().filter(|e| e.0 == w).map(|e| e.1).min();
                let fence = last("fence").expect("every hash's fence is read");
                if let Some(exists) = first("exists") {
                    assert!(fence < exists, "fence before existence for {h}");
                }
                match first("claim") {
                    Some(claim) => {
                        assert!(!missing.contains(h), "a missing blob is not claimed");
                        let exists = last("exists_done").expect("claimed after an existence check");
                        assert!(exists < claim, "existence before claim for {h}");
                    }
                    None => assert!(missing.contains(h), "a present blob is claimed: {h}"),
                }
            }
        }
    }
}

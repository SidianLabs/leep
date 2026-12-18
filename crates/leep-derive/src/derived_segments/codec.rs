//! Bytes of derived segments (ADR 0104, 0105): the index blob, the data
//! blob and the manifest row. FORMATS.md has the same layouts.
//!
//! A segment is a lossless container of derived rows that already exist:
//! a read gives back the bytes a row read would (`skiplist` byte for byte,
//! `history-tree-v4` the same part by ADR 0045's definition). Inside it,
//! changeset ids the rows name are positions: the keys are numbered by a
//! sort key (the generation, in both families), so an ancestor in the same
//! segment is a small backwards distance, and anything else an index into
//! one table of external ids per segment.
//!
//! Families and their columns are one table, [`FAMILIES`]; each column has
//! a codec: its encoding, its decoding, and the equality a row is compared
//! by before it is deleted. Family `content-v1` (ADR 0106) is keyed by
//! content hashes instead (blobs and tree nodes) and holds the code search
//! rows verbatim, ordered by a walk of the heads' trees.

use std::borrow::Cow;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::{ChangesetId, Error, Hash, Result};

pub(crate) use super::merged::RunKeys;
use crate::derived::history_pack;
use crate::derived::{
    DerivedKind, FilterRow, Generation, HistoryTree, LastMerge, LogFilterIndex, RootTree, Skiplist,
};
use crate::search::trigram::{BlobRow, Bloom, StoredBlob, TreeRow};
use crate::search::{BLOB_KEYFRAME_KIND, BLOB_KIND, KEYFRAME_KIND, TREE_KIND};

/// Object kind whose preimage prefix starts every index blob, so no upload
/// can take its address (ADR 0041).
pub const INDEX_KIND: &str = "derived-segment-index-v1";
/// Object kind whose preimage prefix starts every data blob.
pub const DATA_KIND: &str = "derived-segment-data-v1";

/// Family `changeset-v1`: keys are changeset ids.
pub const FAMILY_CHANGESET: u8 = 1;
/// Name of [`FAMILY_CHANGESET`], hashed into its manifest key.
pub const FAMILY_CHANGESET_NAME: &str = "changeset-v1";
/// Family `changeset-v2` (ADR 0105): keys are changeset ids; a column this
/// binary does not know is ignored, never read as damage.
pub const FAMILY_CHANGESET_V2: u8 = 2;
pub const FAMILY_CHANGESET_V2_NAME: &str = "changeset-v2";
/// Family `content-v1` (ADR 0106): keys are blob and tree node hashes, the
/// code search rows; ordered by a depth-first walk of the heads' trees,
/// and holding only rows of what retention keeps live.
pub const FAMILY_CONTENT: u8 = 3;
pub const FAMILY_CONTENT_NAME: &str = "content-v1";

/// Column numbers of `changeset-v1`, fixed forever: a later kind takes a
/// new number and every stored segment stays valid.
pub const COL_SKIPLIST: u8 = 1;
pub const COL_HISTORY_TREE: u8 = 2;

/// Column numbers of `changeset-v2`, fixed forever.
pub const COL_GENERATION: u8 = 1;
pub const COL_LAST_MERGE: u8 = 2;
pub const COL_ROOT_TREE: u8 = 3;
pub const COL_LOG_FILTER: u8 = 4;

/// Column numbers of `content-v1`, fixed forever.
pub const COL_BLOB_TRIGRAMS: u8 = 1;
pub const COL_BLOB_KEYFRAME: u8 = 2;
pub const COL_TREE_TRIGRAMS: u8 = 3;
pub const COL_TREE_KEYFRAME: u8 = 4;

/// Turns a changeset id a row names into its id reference.
pub(crate) type Refer<'a> = &'a mut dyn FnMut(&Hash) -> u64;
/// Reads an id reference back into the id it stands for.
pub(crate) type Resolve<'a, 'b> = &'a mut dyn FnMut(&mut Reader<'b>) -> Result<Hash>;

type EncodeFn = fn(Hash, &[u8], Refer) -> std::result::Result<Vec<u8>, String>;
type DecodeFn = for<'b> fn(Hash, &mut Reader<'b>, Resolve<'_, 'b>) -> Result<Bytes>;

/// One column: the kind it holds and its codec.
pub struct Column {
    pub id: u8,
    pub kind: &'static str,
    /// The row's encoding in a segment; `Err` for a value that does not
    /// decode as its kind (never sealed: the row stays).
    encode: EncodeFn,
    /// The row's value from its encoding, all of which it reads.
    decode: DecodeFn,
    /// Whether a row and a segment value are the same, checked before the
    /// row is deleted.
    pub equal: Equality,
}

/// How a row and a segment value are compared before the row is deleted.
#[derive(Clone, Copy)]
pub enum Equality {
    /// By their bytes (or a kind's own definition of the same value).
    Bytes(fn(&[u8], &[u8]) -> bool),
    /// By the trigram set they stand for, each patch applied to its
    /// keyframe (`blob-trigrams-v2`, ADR 0102): a row may be rewritten as
    /// another patch of the same set, so bytes would leave residue.
    BlobSet,
    /// By the filter they stand for (`tree-trigrams-v2`, ADR 0094).
    Filter,
}

impl Equality {
    /// Whether `b`, read back from a segment, is the value `a` that was
    /// sealed: the kind's own equality, or for the content rows (held
    /// verbatim) their bytes.
    pub fn sealed_as(&self, a: &[u8], b: &[u8]) -> bool {
        match self {
            Equality::Bytes(f) => f(a, b),
            Equality::BlobSet | Equality::Filter => a == b,
        }
    }

    /// The keyframe kind a value of this equality may stand on.
    pub fn keyframe_kind(&self) -> Option<&'static str> {
        match self {
            Equality::Bytes(_) => None,
            Equality::BlobSet => Some(BLOB_KEYFRAME_KIND),
            Equality::Filter => Some(KEYFRAME_KIND),
        }
    }

    /// The keyframe `value` stands on, if it is a patch.
    pub fn base(&self, value: &[u8]) -> Option<Hash> {
        match self {
            Equality::Bytes(_) => None,
            Equality::BlobSet => StoredBlob::parse(value).ok()?.base(),
            Equality::Filter => match TreeRow::parse(value) {
                Ok(TreeRow::Patch(p)) => Some(p.base),
                _ => None,
            },
        }
    }

    /// Whether `row` and `value` stand for the same thing, each patch
    /// resolved by `keyframe`. `None`: one of them cannot be resolved (a
    /// keyframe not stored), so neither is known equal; the row stays.
    pub fn same(
        &self,
        row: &[u8],
        value: &[u8],
        keyframe: &dyn Fn(&Hash) -> Option<Bytes>,
    ) -> Option<bool> {
        let kf = |v: &[u8]| -> Option<Option<Bytes>> {
            match self.base(v) {
                None => Some(None),
                Some(b) => keyframe(&b).map(Some),
            }
        };
        match self {
            Equality::Bytes(f) => Some(f(row, value)),
            Equality::BlobSet => {
                if row == value {
                    return Some(true);
                }
                let (kr, kv) = (kf(row)?, kf(value)?);
                match (
                    BlobRow::of_stored(row, kr.as_deref()),
                    BlobRow::of_stored(value, kv.as_deref()),
                ) {
                    (Ok(a), Ok(b)) => Some(a == b),
                    _ => Some(false),
                }
            }
            Equality::Filter => {
                if row == value {
                    return Some(true);
                }
                let (kr, kv) = (kf(row)?, kf(value)?);
                match (
                    Bloom::of_row(row, kr.as_deref()),
                    Bloom::of_row(value, kv.as_deref()),
                ) {
                    (Ok(a), Ok(b)) => Some(a == b),
                    _ => Some(false),
                }
            }
        }
    }
}

/// How a family numbers its keys, and which keys it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keys {
    /// Changeset ids, ordered by generation; a key whose changeset is no
    /// longer stored is left out.
    Changesets,
    /// Content hashes, ordered by a depth-first walk of the heads' trees;
    /// patch and whole rows only of what retention keeps live (ADR 0106).
    Content,
}

/// A family: its columns, and the store feature that guards its rows.
pub struct Family {
    pub id: u8,
    pub name: &'static str,
    pub columns: &'static [Column],
    /// Recorded before the first row of the family is deleted, so binaries
    /// that cannot read the family refuse the store.
    pub feature: &'static str,
    /// Whether an index blob may name columns this binary does not know:
    /// they are ignored, never merged and never dropped (ADR 0105).
    /// `changeset-v1` cannot be: ADR 0104 binaries read an unknown column as
    /// damage and drop the segment.
    pub tolerant: bool,
    pub keys: Keys,
    /// Uncompressed bytes a block holds before it is closed, and the zstd
    /// level of blocks: writer's choices (the block directory says where
    /// each block lies, so any size reads).
    pub block_bytes: usize,
    pub zstd_level: i32,
    /// Columns a key is expected to have before it is sealed without
    /// waiting `lone_wait` for the others; none in `content-v1`, whose
    /// columns are independent.
    pub expected: u64,
}

impl Family {
    pub fn column(&self, col: u8) -> Option<&'static Column> {
        self.columns.iter().find(|c| c.id == col)
    }

    /// Bit `c` for every column this binary knows.
    pub fn mask(&self) -> u64 {
        self.columns.iter().fold(0, |m, c| m | 1 << c.id)
    }

    /// Key of the family's manifest row.
    pub fn manifest_key(&self) -> Hash {
        Hash::of_object("derived-segment-family", self.name.as_bytes())
    }

    /// The column holding `kind`.
    pub fn column_of(&self, kind: &str) -> Option<u8> {
        self.columns.iter().find(|c| c.kind == kind).map(|c| c.id)
    }

    /// Bit `c` for every column holding keyframes (`content-v1`): never
    /// left out of a merge, since a live patch may stand on the keyframe of
    /// a blob or tree no head holds (ADR 0102).
    pub fn keyframe_mask(&self) -> u64 {
        if self.keys != Keys::Content {
            return 0;
        }
        (1 << COL_BLOB_KEYFRAME) | (1 << COL_TREE_KEYFRAME)
    }

    /// Bit `c` for every column a merge keeps whether retention keeps the
    /// key live or not (`content-v1`): the keyframes, which the compactor
    /// leaves out only once no stored patch names them (ADR 0109), and the
    /// directory filters. A stored directory filter must mean its whole
    /// subtree's filters are stored (`search::index`, `tree_row_unstored`),
    /// and filters die from the root down in no order a merge can follow,
    /// so a dead filter left out could leave a stored ancestor (a row, or a
    /// value in a segment not rewritten) over a subtree with no filter. An
    /// expiry round removes them root first instead (ADR 0109,
    /// `search::filter_expiry`).
    pub fn merge_kept_mask(&self) -> u64 {
        if self.keys != Keys::Content {
            return 0;
        }
        self.keyframe_mask() | (1 << COL_TREE_TRIGRAMS)
    }
}

fn bytes_equal(a: &[u8], b: &[u8]) -> bool {
    a == b
}

/// Every family this binary reads and writes.
pub static FAMILIES: &[Family] = &[
    Family {
        id: FAMILY_CHANGESET,
        name: FAMILY_CHANGESET_NAME,
        columns: &[
            Column {
                id: COL_SKIPLIST,
                kind: Skiplist::NAME,
                encode: encode_skiplist,
                decode: decode_skiplist,
                equal: Equality::Bytes(bytes_equal),
            },
            Column {
                id: COL_HISTORY_TREE,
                kind: HistoryTree::NAME,
                encode: encode_history,
                decode: decode_history,
                equal: Equality::Bytes(history_pack::same_part),
            },
        ],
        feature: super::FEATURE,
        tolerant: false,
        keys: Keys::Changesets,
        block_bytes: BLOCK_BYTES,
        zstd_level: ZSTD_LEVEL,
        expected: (1 << COL_SKIPLIST) | (1 << COL_HISTORY_TREE),
    },
    Family {
        id: FAMILY_CHANGESET_V2,
        name: FAMILY_CHANGESET_V2_NAME,
        columns: &[
            Column {
                id: COL_GENERATION,
                kind: Generation::NAME,
                encode: encode_u64,
                decode: decode_u64,
                equal: Equality::Bytes(bytes_equal),
            },
            Column {
                id: COL_LAST_MERGE,
                kind: LastMerge::NAME,
                encode: encode_u64,
                decode: decode_u64,
                equal: Equality::Bytes(bytes_equal),
            },
            Column {
                id: COL_ROOT_TREE,
                kind: RootTree::NAME,
                encode: encode_hash,
                decode: decode_hash,
                equal: Equality::Bytes(bytes_equal),
            },
            Column {
                id: COL_LOG_FILTER,
                kind: LogFilterIndex::NAME,
                encode: encode_log_filter,
                decode: decode_log_filter,
                // A merge over the side budget stores a superset (ADR 0047),
                // so two right rows of one changeset may differ: only the
                // same bytes let a row go.
                equal: Equality::Bytes(bytes_equal),
            },
        ],
        feature: super::FEATURE_2,
        tolerant: true,
        keys: Keys::Changesets,
        block_bytes: BLOCK_BYTES,
        zstd_level: ZSTD_LEVEL,
        expected: (1 << COL_GENERATION)
            | (1 << COL_LAST_MERGE)
            | (1 << COL_ROOT_TREE)
            | (1 << COL_LOG_FILTER),
    },
    Family {
        id: FAMILY_CONTENT,
        name: FAMILY_CONTENT_NAME,
        columns: &[
            Column {
                id: COL_BLOB_TRIGRAMS,
                kind: BLOB_KIND,
                encode: encode_blob_row,
                decode: decode_verbatim,
                equal: Equality::BlobSet,
            },
            Column {
                id: COL_BLOB_KEYFRAME,
                kind: BLOB_KEYFRAME_KIND,
                encode: encode_blob_keyframe,
                decode: decode_verbatim,
                // One encoding per set: every write of it is the same.
                equal: Equality::Bytes(bytes_equal),
            },
            Column {
                id: COL_TREE_TRIGRAMS,
                kind: TREE_KIND,
                encode: encode_tree_row,
                decode: decode_verbatim,
                equal: Equality::Filter,
            },
            Column {
                id: COL_TREE_KEYFRAME,
                kind: KEYFRAME_KIND,
                encode: encode_tree_keyframe,
                decode: decode_verbatim,
                equal: Equality::Bytes(bytes_equal),
            },
        ],
        feature: super::FEATURE_3,
        tolerant: true,
        keys: Keys::Content,
        block_bytes: CONTENT_BLOCK_BYTES,
        zstd_level: CONTENT_ZSTD_LEVEL,
        expected: 0,
    },
];

/// The family numbered `id`, if this binary knows it.
pub fn family(id: u8) -> Option<&'static Family> {
    FAMILIES.iter().find(|f| f.id == id)
}

/// The number of the family named `name`.
pub fn family_by_name(name: &str) -> Option<u8> {
    FAMILIES.iter().find(|f| f.name == name).map(|f| f.id)
}

/// Columns this binary can decode, per family.
fn known_column(family_id: u8, col: u8) -> bool {
    family(family_id).is_some_and(|f| f.column(col).is_some())
}

const VERSION: u8 = 1;
const MANIFEST_VERSION: u8 = 1;

/// Rows a block holds before it is closed, by uncompressed bytes: a hit
/// decompresses one block. Tests use small blocks so every test has many.
pub(crate) const BLOCK_BYTES: usize = if cfg!(test) { 300 } else { 64 << 10 };
/// zstd level of blocks: segments are written once in the background and
/// read many times.
const ZSTD_LEVEL: i32 = 9;
/// Blocks of `content-v1` (ADR 0106): larger and compressed harder, since
/// the search rows repeat across rows (a directory's filter holds every
/// bit of its subdirectories', its neighbour in the walk) more than within
/// one, and a dense filter alone is 64 KiB. Measured on corpus B's search
/// rows: 64 KiB at level 9 3.02 MB, 512 KiB at level 17 2.82 MB.
const CONTENT_BLOCK_BYTES: usize = if cfg!(test) { 1200 } else { 512 << 10 };
const CONTENT_ZSTD_LEVEL: i32 = 17;
/// Largest block a reader decompresses, so a damaged length cannot make it
/// allocate without bound.
const BLOCK_MAX: u64 = 16 << 20;
/// Most keys a reader accepts in one segment.
const ROWS_MAX: u64 = 1 << 22;

/// Retired blobs the manifest remembers, for reporting (1,024 segments);
/// beyond this the oldest are forgotten and collected as plain orphans.
pub const MAX_RETIRED: usize = 2048;

fn bad(what: &str) -> Error {
    Error::Encoding(format!("derived segment: {what}"))
}

pub(crate) fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub(crate) struct Reader<'a> {
    pub(crate) b: &'a [u8],
    pub(crate) pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(b: &'a [u8]) -> Self {
        Reader { b, pos: 0 }
    }

    pub(crate) fn left(&self) -> usize {
        self.b.len() - self.pos
    }

    pub(crate) fn byte(&mut self) -> Result<u8> {
        let b = *self.b.get(self.pos).ok_or_else(|| bad("truncated"))?;
        self.pos += 1;
        Ok(b)
    }

    pub(crate) fn varint(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            v |= ((b & 0x7f) as u64) << shift;
            if b < 0x80 {
                // One encoding per value: no trailing zero groups.
                if b == 0 && shift > 0 {
                    return Err(bad("varint not minimal"));
                }
                return Ok(v);
            }
        }
        Err(bad("varint too long"))
    }

    /// A count of items each at least `each` bytes long.
    pub(crate) fn count(&mut self, each: usize) -> Result<usize> {
        let n = self.varint()?;
        if n.saturating_mul(each as u64) > self.left() as u64 {
            return Err(bad("count past the end"));
        }
        Ok(n as usize)
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.left() {
            return Err(bad("truncated"));
        }
        let s = &self.b[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    pub(crate) fn hash(&mut self) -> Result<Hash> {
        Ok(Hash(self.take(32)?.try_into().expect("32 bytes")))
    }

    fn u32(&mut self) -> Result<u32> {
        u32::try_from(self.varint()?).map_err(|_| bad("number out of range"))
    }
}

/// `leep:<kind>\0`.
fn prefix(kind: &str) -> Vec<u8> {
    let mut p = leep_core::hash::OBJECT_DOMAIN.to_vec();
    p.extend_from_slice(kind.as_bytes());
    p.push(0);
    p
}

/// Whether `data` starts like an index or data blob of a segment.
pub fn has_segment_prefix(data: &[u8]) -> bool {
    data.starts_with(&prefix(INDEX_KIND)) || data.starts_with(&prefix(DATA_KIND))
}

/// Whether `data` stored at `hash` is an index or data blob of a segment.
pub fn is_segment_blob(hash: &Hash, data: &[u8]) -> bool {
    (data.starts_with(&prefix(INDEX_KIND)) || data.starts_with(&prefix(DATA_KIND)))
        && Hash::of_blob(data) == *hash
}

/// A fresh nonce: process-random keys mixed with the time.
pub(crate) fn nonce() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    h.finish()
}

// --- the manifest ----------------------------------------------------------

/// One live segment as the manifest names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentRef {
    pub index: Hash,
    pub data: Hash,
    /// Keys in the segment.
    pub rows: u32,
    /// Columns readers may use: bit `c` for column `c`. `repair drop`
    /// clears a column's bit without rewriting the segment.
    pub columns: u64,
    /// Bytes of the data blob, for the merge caps.
    pub data_len: u32,
}

impl SegmentRef {
    pub fn has(&self, col: u8) -> bool {
        col < 64 && self.columns & (1 << col) != 0
    }
}

/// The manifest row of one family.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub family: u8,
    /// Grows with every write (the previous value plus one, or the writer's
    /// clock in microseconds if that is more), so a reader never goes back to
    /// an older manifest it reads late, and one written over a damaged row
    /// still sorts after what readers held.
    pub seq: u64,
    /// Live segments, oldest first. A key in several answers from the
    /// newest that has the column.
    pub live: Vec<SegmentRef>,
    /// Blobs of segments no longer live and perhaps still stored, oldest
    /// first. Blob GC collects them like orphans; this only reports them
    /// apart.
    pub retired: Vec<Hash>,
}

/// Why a manifest row is not a [`Manifest`] this binary can use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestFault {
    /// The checksum or the structure is wrong: damage.
    Damaged(String),
    /// The checksum holds but the version, flags or family are unknown: a
    /// newer binary wrote it. Never treated as damage, never replaced.
    Newer(String),
}

impl Manifest {
    pub fn new(family: u8) -> Self {
        Manifest {
            family,
            seq: 0,
            live: Vec::new(),
            retired: Vec::new(),
        }
    }

    /// `version, flags, family, u64 seq, u32 live count, (index, data, u32
    /// rows, u64 columns, u32 data bytes)*, u32 retired count, hash*, BLAKE3
    /// of everything before`. Integers big-endian.
    pub fn encode(&self) -> Bytes {
        let mut out =
            Vec::with_capacity(3 + 8 + 4 + self.live.len() * 80 + 4 + self.retired.len() * 32 + 32);
        out.push(MANIFEST_VERSION);
        out.push(0);
        out.push(self.family);
        out.extend_from_slice(&self.seq.to_be_bytes());
        out.extend_from_slice(&(self.live.len() as u32).to_be_bytes());
        for s in &self.live {
            out.extend_from_slice(&s.index.0);
            out.extend_from_slice(&s.data.0);
            out.extend_from_slice(&s.rows.to_be_bytes());
            out.extend_from_slice(&s.columns.to_be_bytes());
            out.extend_from_slice(&s.data_len.to_be_bytes());
        }
        out.extend_from_slice(&(self.retired.len() as u32).to_be_bytes());
        for h in &self.retired {
            out.extend_from_slice(&h.0);
        }
        let sum = Hash::of_blob(&out);
        out.extend_from_slice(&sum.0);
        Bytes::from(out)
    }

    pub fn decode(v: &[u8]) -> Result<Manifest> {
        Self::parse(v).map_err(|f| match f {
            ManifestFault::Damaged(m) | ManifestFault::Newer(m) => {
                Error::Encoding(format!("derived segment manifest: {m}"))
            }
        })
    }

    /// [`Manifest::decode`], telling damage from a newer format.
    pub fn parse(v: &[u8]) -> std::result::Result<Manifest, ManifestFault> {
        let bad = |what: &str| ManifestFault::Damaged(what.to_string());
        if v.len() < 32 + 3 {
            return Err(bad("short"));
        }
        let (body, sum) = v.split_at(v.len() - 32);
        if Hash::of_blob(body).0 != sum {
            return Err(bad("checksum"));
        }
        let newer = |what: &str| ManifestFault::Newer(what.to_string());
        if body[0] != MANIFEST_VERSION {
            return Err(newer("unknown version"));
        }
        if body[1] != 0 {
            return Err(newer("unknown flags"));
        }
        let family = body[2];
        if self::family(family).is_none() {
            return Err(newer("unknown family"));
        }
        let mut at = 3;
        let mut take = |n: usize| -> std::result::Result<&[u8], ManifestFault> {
            let s = body.get(at..at + n).ok_or_else(|| bad("truncated"))?;
            at += n;
            Ok(s)
        };
        let seq = u64::from_be_bytes(take(8)?.try_into().unwrap());
        let n = u32::from_be_bytes(take(4)?.try_into().unwrap()) as usize;
        let mut live = Vec::with_capacity(n.min(4096));
        for _ in 0..n {
            let index = Hash(take(32)?.try_into().unwrap());
            let data = Hash(take(32)?.try_into().unwrap());
            let rows = u32::from_be_bytes(take(4)?.try_into().unwrap());
            let columns = u64::from_be_bytes(take(8)?.try_into().unwrap());
            let data_len = u32::from_be_bytes(take(4)?.try_into().unwrap());
            live.push(SegmentRef {
                index,
                data,
                rows,
                columns,
                data_len,
            });
        }
        let r = u32::from_be_bytes(take(4)?.try_into().unwrap()) as usize;
        let mut retired = Vec::with_capacity(r.min(4096));
        for _ in 0..r {
            retired.push(Hash(take(32)?.try_into().unwrap()));
        }
        if at != body.len() {
            return Err(bad("trailing bytes"));
        }
        Ok(Manifest {
            family,
            seq,
            live,
            retired,
        })
    }

    /// Every blob a live segment is made of: blob GC never condemns these.
    pub fn live_blobs(&self) -> impl Iterator<Item = Hash> + '_ {
        self.live.iter().flat_map(|s| [s.index, s.data])
    }

    /// Remember `segments`' blobs as retired, unless a live segment still
    /// uses them; the list keeps the newest [`MAX_RETIRED`].
    pub fn retire(&mut self, segments: impl IntoIterator<Item = SegmentRef>) {
        for s in segments {
            for h in [s.index, s.data] {
                if !self.retired.contains(&h) {
                    self.retired.push(h);
                }
            }
        }
        let live: std::collections::HashSet<Hash> = self.live_blobs().collect();
        self.retired.retain(|h| !live.contains(h));
        if self.retired.len() > MAX_RETIRED {
            let extra = self.retired.len() - MAX_RETIRED;
            self.retired.drain(..extra);
        }
    }
}

// --- encoding a segment ----------------------------------------------------

/// One key to seal: its sort key (which orders the segment: the
/// generation, so ancestors come first) and the values of the columns it
/// has, as read from rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealRow {
    pub key: Hash,
    pub order: u64,
    pub values: Vec<(u8, Bytes)>,
}

/// A segment ready to store: both blobs and the manifest entry naming it.
pub struct Encoded {
    pub index: (Hash, Bytes),
    pub data: (Hash, Bytes),
    pub seg: SegmentRef,
}

/// A row value that cannot go into a segment: it does not decode, or its
/// checksum or structure is wrong. The caller leaves the row as it is.
#[derive(Debug)]
pub struct BadValue {
    pub key: Hash,
    pub col: u8,
    pub why: String,
}

/// Encode `rows` (distinct keys) as one segment of `family`. Values that do
/// not decode as their column's kind are left out and returned, so a
/// damaged row is never copied into a segment.
pub fn encode(family: u8, rows: &[SealRow], nonce: u64) -> Result<(Encoded, Vec<BadValue>)> {
    let Some(fam) = self::family(family) else {
        return Err(Error::Invalid(format!(
            "unknown derived segment family {family}"
        )));
    };
    // Ordinals: `(order, key)` order, so ancestors come first.
    let mut by_ord: Vec<&SealRow> = rows.iter().collect();
    by_ord.sort_by_key(|r| (r.order, r.key));
    if by_ord.windows(2).any(|w| w[0].key == w[1].key) {
        return Err(Error::Invalid(
            "a key is sealed twice in one segment".into(),
        ));
    }
    let n = by_ord.len();
    let ord_of: std::collections::HashMap<Hash, u32> = by_ord
        .iter()
        .enumerate()
        .map(|(o, r)| (r.key, o as u32))
        .collect();
    let mut ext = Externals::default();
    let mut bad_values = Vec::new();
    // Per column (ascending), each present row's encoding by ordinal.
    let mut cols: std::collections::BTreeMap<u8, Vec<Option<Vec<u8>>>> = Default::default();
    for (o, r) in by_ord.iter().enumerate() {
        let mut seen = 0u64;
        for (col, value) in &r.values {
            let Some(column) = fam.column(*col).filter(|_| seen & (1 << col) == 0) else {
                return Err(Error::Invalid(format!("bad column {col} for {}", r.key)));
            };
            seen |= 1 << col;
            let mut refer = |id: &Hash| -> u64 {
                match ord_of.get(id) {
                    Some(&p) if (p as usize) < o => 2 * (o as u64 - 1 - p as u64),
                    _ => 2 * ext.index(*id) + 1,
                }
            };
            let enc = (column.encode)(r.key, value, &mut refer);
            match enc {
                Ok(e) => cols.entry(*col).or_insert_with(|| vec![None; n])[o] = Some(e),
                Err(why) => bad_values.push(BadValue {
                    key: r.key,
                    col: *col,
                    why,
                }),
            }
        }
    }
    let nonce_bytes = nonce.to_be_bytes();
    let mut data = prefix(DATA_KIND);
    data.push(VERSION);
    data.extend_from_slice(&nonce_bytes);
    put_varint(&mut data, ext.ids.len() as u64);
    for id in &ext.ids {
        data.extend_from_slice(&id.0);
    }
    // Column directories, filled as blocks are written.
    let mut dirs: Vec<(u8, Vec<u8>, Vec<BlockRef>)> = Vec::new();
    let mut z = zstd::bulk::Compressor::new(fam.zstd_level)
        .map_err(|e| Error::Other(format!("zstd: {e}")))?;
    for (col, rows) in &cols {
        let mut present = vec![0u8; n.div_ceil(8)];
        let mut blocks = Vec::new();
        let mut buf: Vec<u8> = Vec::new();
        let mut first = 0u32;
        let mut flush = |buf: &mut Vec<u8>, first: u32, data: &mut Vec<u8>| -> Result<()> {
            let packed = z
                .compress(buf)
                .map_err(|e| Error::Other(format!("zstd: {e}")))?;
            blocks.push(BlockRef {
                first,
                offset: data.len() as u64,
                len: packed.len() as u32,
                raw: buf.len() as u32,
            });
            data.extend_from_slice(&packed);
            buf.clear();
            Ok(())
        };
        for (o, row) in rows.iter().enumerate() {
            let Some(row) = row else { continue };
            if buf.is_empty() {
                first = o as u32;
            }
            present[o / 8] |= 1 << (o % 8);
            put_varint(&mut buf, row.len() as u64);
            buf.extend_from_slice(row);
            if buf.len() >= fam.block_bytes {
                flush(&mut buf, first, &mut data)?;
            }
        }
        if !buf.is_empty() {
            flush(&mut buf, first, &mut data)?;
        }
        dirs.push((*col, present, blocks));
    }
    let data_hash = Hash::of_blob(&data);
    let mut index = prefix(INDEX_KIND);
    index.push(VERSION);
    index.extend_from_slice(&nonce_bytes);
    put_varint(&mut index, family as u64);
    put_varint(&mut index, n as u64);
    let mut keys: Vec<(Hash, u32)> = ord_of.iter().map(|(k, o)| (*k, *o)).collect();
    keys.sort_unstable();
    for (k, _) in &keys {
        index.extend_from_slice(&k.0);
    }
    for (_, o) in &keys {
        put_varint(&mut index, *o as u64);
    }
    put_varint(&mut index, dirs.len() as u64);
    let mut columns = 0u64;
    for (col, present, blocks) in &dirs {
        columns |= 1 << col;
        put_varint(&mut index, *col as u64);
        index.extend_from_slice(present);
        put_varint(&mut index, blocks.len() as u64);
        for b in blocks {
            put_varint(&mut index, b.first as u64);
            put_varint(&mut index, b.offset);
            put_varint(&mut index, b.len as u64);
            put_varint(&mut index, b.raw as u64);
        }
    }
    index.extend_from_slice(&data_hash.0);
    put_varint(&mut index, data.len() as u64);
    let index_hash = Hash::of_blob(&index);
    let seg = SegmentRef {
        index: index_hash,
        data: data_hash,
        rows: n as u32,
        columns,
        data_len: data.len() as u32,
    };
    Ok((
        Encoded {
            index: (index_hash, Bytes::from(index)),
            data: (data_hash, Bytes::from(data)),
            seg,
        },
        bad_values,
    ))
}

/// Ids outside the segment (or not before the row naming them), numbered
/// by first use.
#[derive(Default)]
struct Externals {
    ids: Vec<Hash>,
    at: std::collections::HashMap<Hash, u64>,
}

impl Externals {
    fn index(&mut self, id: Hash) -> u64 {
        *self.at.entry(id).or_insert_with(|| {
            self.ids.push(id);
            self.ids.len() as u64 - 1
        })
    }
}

/// `count, id reference*, first generation, (previous - this)*`.
fn encode_skiplist(key: Hash, value: &[u8], refer: Refer) -> std::result::Result<Vec<u8>, String> {
    let list = Skiplist::decode_of(ChangesetId(key), value).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(4 + 3 * list.len());
    put_varint(&mut out, list.len() as u64);
    for e in &list {
        put_varint(&mut out, refer(&e.id.0));
    }
    let mut prev = None;
    for e in &list {
        match prev {
            None => put_varint(&mut out, e.generation),
            Some(p) => put_varint(&mut out, p - e.generation),
        }
        prev = Some(e.generation);
    }
    Ok(out)
}

/// `table length, id reference*, then part 0's bytes after its table`. The
/// checksum is left out: it is a function of the key and those bytes.
fn encode_history(key: Hash, value: &[u8], refer: Refer) -> std::result::Result<Vec<u8>, String> {
    let cs = ChangesetId(key);
    history_pack::decode_root(cs, value).map_err(|e| e.to_string())?;
    let rest = history_pack::canonical(value).map_err(|e| e.to_string())?;
    let mut r = Reader::new(&rest);
    let t = r.count(32).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(rest.len());
    put_varint(&mut out, t as u64);
    for _ in 0..t {
        let id = r.hash().map_err(|e| e.to_string())?;
        put_varint(&mut out, refer(&id));
    }
    out.extend_from_slice(&rest[r.pos..]);
    Ok(out)
}

/// `generation` and `last_merge-v1`: the eight big-endian bytes as they
/// are. In generation order they compress to about one byte a row, better
/// than varints would (ADR 0105, measured).
fn encode_u64(_: Hash, value: &[u8], _: Refer) -> std::result::Result<Vec<u8>, String> {
    if value.len() != 8 {
        return Err(format!("{} bytes, not 8", value.len()));
    }
    Ok(value.to_vec())
}

/// `root_tree`: the 32 bytes as they are.
fn encode_hash(_: Hash, value: &[u8], _: Refer) -> std::result::Result<Vec<u8>, String> {
    if value.len() != 32 {
        return Err(format!("{} bytes, not 32", value.len()));
    }
    Ok(value.to_vec())
}

/// `log-filter-v1`: the row as it is. Sealed only if it decodes and is its
/// own canonical encoding: a policy, so a segment never holds a value its
/// kind would not write (its reader accepts non-minimal varints); decoding
/// gives back the bytes without parsing them.
fn encode_log_filter(_: Hash, value: &[u8], _: Refer) -> std::result::Result<Vec<u8>, String> {
    let row = FilterRow::decode(value).map_err(|e| e.to_string())?;
    if row.encode() != value {
        return Err("not the canonical encoding".into());
    }
    Ok(value.to_vec())
}

/// `blob-trigrams-v2`: the row as it is. Sealed only if it parses as its
/// kind: a whole row (or "not indexed") that decodes, or a patch whose
/// header and lists parse (its fit to its keyframe is checked where it is
/// read, as for a row).
fn encode_blob_row(_: Hash, value: &[u8], _: Refer) -> std::result::Result<Vec<u8>, String> {
    match StoredBlob::parse(value).map_err(|e| e.to_string())? {
        StoredBlob::Whole(_) => {
            BlobRow::decode(value).map_err(|e| e.to_string())?;
        }
        StoredBlob::Patch(p) => p.check().map_err(|e| e.to_string())?,
    }
    Ok(value.to_vec())
}

/// `blob-trigrams-keyframe-v2`: the row as it is, only a whole indexed set.
fn encode_blob_keyframe(_: Hash, value: &[u8], _: Refer) -> std::result::Result<Vec<u8>, String> {
    match BlobRow::decode(value).map_err(|e| e.to_string())? {
        BlobRow::Trigrams(_) => Ok(value.to_vec()),
        BlobRow::NotIndexed(_) => Err("a keyframe that is not a whole set".into()),
    }
}

/// `tree-trigrams-v2`: the row as it is, if it parses as its kind (a whole
/// filter that decodes, saturated, or a patch whose lists parse).
fn encode_tree_row(_: Hash, value: &[u8], _: Refer) -> std::result::Result<Vec<u8>, String> {
    match TreeRow::parse(value).map_err(|e| e.to_string())? {
        TreeRow::Keyframe(k) => {
            Bloom::decode(k).map_err(|e| e.to_string())?;
        }
        TreeRow::Saturated => {}
        TreeRow::Patch(p) => p.check().map_err(|e| e.to_string())?,
    }
    Ok(value.to_vec())
}

/// `tree-trigrams-keyframe-v2`: the row as it is, only a whole filter.
fn encode_tree_keyframe(_: Hash, value: &[u8], _: Refer) -> std::result::Result<Vec<u8>, String> {
    match TreeRow::parse(value).map_err(|e| e.to_string())? {
        TreeRow::Keyframe(k) => {
            Bloom::decode(k).map_err(|e| e.to_string())?;
            Ok(value.to_vec())
        }
        _ => Err("a keyframe that is not a whole filter".into()),
    }
}

fn decode_skiplist<'b>(_: Hash, r: &mut Reader<'b>, id: Resolve<'_, 'b>) -> Result<Bytes> {
    let k = r.count(2)?;
    let mut ids = Vec::with_capacity(k);
    for _ in 0..k {
        ids.push(id(r)?);
    }
    let mut out = Vec::with_capacity(40 * k);
    let mut prev: Option<u64> = None;
    for i in ids {
        let g = match prev {
            None => r.varint()?,
            Some(p) => {
                let d = r.varint()?;
                if d == 0 || d > p {
                    return Err(bad("skiplist generations do not descend"));
                }
                p - d
            }
        };
        prev = Some(g);
        out.extend_from_slice(&i.0);
        out.extend_from_slice(&g.to_be_bytes());
    }
    Ok(Bytes::from(out))
}

fn decode_history<'b>(key: Hash, r: &mut Reader<'b>, id: Resolve<'_, 'b>) -> Result<Bytes> {
    let t = r.count(1)?;
    let mut rest = Vec::with_capacity(r.left() + 32 * t);
    put_varint(&mut rest, t as u64);
    for _ in 0..t {
        rest.extend_from_slice(&id(r)?.0);
    }
    rest.extend_from_slice(r.take(r.left())?);
    Ok(history_pack::part0_from_rest(ChangesetId(key), &rest))
}

fn decode_u64<'b>(_: Hash, r: &mut Reader<'b>, _: Resolve<'_, 'b>) -> Result<Bytes> {
    Ok(Bytes::copy_from_slice(r.take(8)?))
}

fn decode_hash<'b>(_: Hash, r: &mut Reader<'b>, _: Resolve<'_, 'b>) -> Result<Bytes> {
    Ok(Bytes::copy_from_slice(&r.hash()?.0))
}

/// The row's bytes as they are: the data blob is checked by address, and
/// the kind's own reader checks the value where it is used, so a value
/// that would not parse is never counted as segment damage.
fn decode_log_filter<'b>(_: Hash, r: &mut Reader<'b>, _: Resolve<'_, 'b>) -> Result<Bytes> {
    Ok(Bytes::copy_from_slice(r.take(r.left())?))
}

/// Code search rows (`content-v1`): the bytes as they are, for the same
/// reason as [`decode_log_filter`]; search reads them as it reads rows.
fn decode_verbatim<'b>(_: Hash, r: &mut Reader<'b>, _: Resolve<'_, 'b>) -> Result<Bytes> {
    Ok(Bytes::copy_from_slice(r.take(r.left())?))
}

// --- decoding --------------------------------------------------------------

/// Where a column's block lies in the data blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockRef {
    /// The first ordinal it holds; it runs to the next block's first.
    pub first: u32,
    pub offset: u64,
    pub len: u32,
    /// Bytes once decompressed.
    pub raw: u32,
}

#[derive(Clone, Debug)]
pub struct ColumnIndex {
    pub id: u8,
    /// Bit `o` set: ordinal `o` has a value.
    present: Vec<u8>,
    pub blocks: Vec<BlockRef>,
}

impl ColumnIndex {
    fn has(&self, o: u32) -> bool {
        self.present[o as usize / 8] & (1 << (o % 8)) != 0
    }

    /// Present ordinals in `from..to`, by popcount: a block can hold
    /// thousands of ordinals and this runs on every lookup.
    fn count(&self, from: u32, to: u32) -> usize {
        if from >= to {
            return 0;
        }
        let (from, to) = (from as usize, to as usize);
        let (fb, tb) = (from / 8, to / 8);
        let bits = &self.present;
        if fb == tb {
            let span = (bits[fb] >> (from % 8)) as u32 & ((1u32 << (to - from)) - 1);
            return span.count_ones() as usize;
        }
        let mut n = (bits[fb] >> (from % 8)).count_ones() as usize;
        let mid = &bits[fb + 1..tb];
        let mut words = mid.chunks_exact(8);
        for w in &mut words {
            n += u64::from_le_bytes(w.try_into().expect("8 bytes")).count_ones() as usize;
        }
        n += words
            .remainder()
            .iter()
            .map(|b| b.count_ones() as usize)
            .sum::<usize>();
        if to % 8 != 0 {
            n += (bits[tb] & ((1u8 << (to % 8)) - 1)).count_ones() as usize;
        }
        n
    }
}

/// An index blob, decoded: what servers keep in memory. Its keys are held
/// once: by the index itself as decoded (about 40 bytes a key), or, once
/// the merged index has folded the segment, by a run of the merged index
/// (see [`super::merged`]), which this index then reads them from.
#[derive(Clone, Debug)]
pub struct SegmentIndex {
    pub hash: Hash,
    pub nonce: u64,
    pub family: u8,
    n: u32,
    keys: KeyStore,
    pub columns: Arc<[ColumnIndex]>,
    pub data: Hash,
    pub data_len: u64,
}

/// Where a segment index's keys are. In memory only: the index blob is the
/// same either way.
#[derive(Clone, Debug)]
enum KeyStore {
    Own {
        /// Ascending.
        keys: Vec<Hash>,
        /// The ordinal of `keys[i]`.
        ord_of: Vec<u32>,
        /// The position in `keys` of ordinal `o`.
        key_at: Vec<u32>,
    },
    /// Held by a run of the merged index, as `slot`, whose ordinals start
    /// at `base` in the run's ordinal table.
    Shared {
        run: Arc<RunKeys>,
        slot: u32,
        base: u32,
    },
}

/// Where a key's value of one column is: its ordinal, its block and its
/// place among the block's rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loc {
    pub ord: u32,
    pub col: usize,
    pub block: usize,
    pub rank: usize,
}

pub fn decode_index(hash: &Hash, bytes: &[u8]) -> Result<SegmentIndex> {
    if Hash::of_blob(bytes) != *hash {
        return Err(bad("index address mismatch"));
    }
    parse_index(hash, bytes)
}

/// A value a segment holds: its key, column and bytes.
pub type Value = (Hash, u8, Bytes);

/// Decode an index blob and its data blob without checking addresses or
/// that the index names this data blob, then every value: for fuzzing the
/// parsers past the checksums. Never used to read a store. Gives the
/// family too.
#[doc(hidden)]
pub fn read_unchecked(index: &[u8], data: &[u8]) -> Result<(u8, Vec<Value>)> {
    let mut idx = parse_index(&Hash::of_blob(index), index)?;
    idx.data = Hash::of_blob(data);
    idx.data_len = data.len() as u64;
    for c in idx.columns.iter() {
        if c.blocks.iter().any(|b| {
            b.offset
                .checked_add(b.len as u64)
                .is_none_or(|e| e > idx.data_len)
        }) {
            return Err(bad("block past the data blob"));
        }
    }
    let d = decode_data(&idx, &idx.data.clone(), Bytes::copy_from_slice(data))?;
    Ok((idx.family, read_all(&idx, &d)?))
}

fn parse_index(hash: &Hash, bytes: &[u8]) -> Result<SegmentIndex> {
    let p = prefix(INDEX_KIND);
    if !bytes.starts_with(&p) {
        return Err(bad("not an index blob"));
    }
    let mut r = Reader::new(&bytes[p.len()..]);
    if r.byte()? != VERSION {
        return Err(bad("unknown index version"));
    }
    let nonce = u64::from_be_bytes(r.take(8)?.try_into().unwrap());
    let family = u8::try_from(r.varint()?).map_err(|_| bad("unknown family"))?;
    let Some(fam) = self::family(family) else {
        return Err(bad("unknown family"));
    };
    let n = r.count(33)?;
    if n as u64 > ROWS_MAX {
        return Err(bad("too many keys"));
    }
    let mut keys = Vec::with_capacity(n);
    for _ in 0..n {
        keys.push(r.hash()?);
    }
    if !keys.windows(2).all(|w| w[0] < w[1]) {
        return Err(bad("keys not sorted"));
    }
    let mut ord_of: Vec<u32> = Vec::with_capacity(n);
    let mut key_at = vec![u32::MAX; n];
    for i in 0..n {
        let o = r.u32()?;
        if o as usize >= n || key_at[o as usize] != u32::MAX {
            return Err(bad("ordinals are not a permutation"));
        }
        key_at[o as usize] = i as u32;
        ord_of.push(o);
    }
    let c = r.count(2)?;
    let mut columns: Vec<ColumnIndex> = Vec::with_capacity(c);
    for _ in 0..c {
        let id = u8::try_from(r.varint()?).map_err(|_| bad("column out of range"))?;
        // A column number is a bit of the manifest's mask.
        if id >= 64 || (!fam.tolerant && fam.column(id).is_none()) {
            return Err(bad("unknown column"));
        }
        if columns.last().is_some_and(|l| l.id >= id) {
            return Err(bad("columns not ascending"));
        }
        let present = r.take(n.div_ceil(8))?.to_vec();
        if n % 8 != 0 && present.last().is_some_and(|b| b >> (n % 8) != 0) {
            return Err(bad("presence bits past the last key"));
        }
        let b = r.count(4)?;
        let mut blocks: Vec<BlockRef> = Vec::with_capacity(b);
        for _ in 0..b {
            let first = r.u32()?;
            let offset = r.varint()?;
            let len = r.u32()?;
            let raw = r.u32()?;
            if blocks.last().is_some_and(|l| l.first >= first) || first as usize >= n {
                return Err(bad("blocks not ascending"));
            }
            if raw as u64 > BLOCK_MAX {
                return Err(bad("block too long"));
            }
            blocks.push(BlockRef {
                first,
                offset,
                len,
                raw,
            });
        }
        let col = ColumnIndex {
            id,
            present,
            blocks,
        };
        // Every block starts at a present ordinal, the first at the first,
        // and no column is listed without values.
        let first_present = (0..n as u32).find(|&o| col.has(o));
        if first_present.is_none()
            || col.blocks.first().map(|b| b.first) != first_present
            || col.blocks.iter().any(|b| !col.has(b.first))
        {
            return Err(bad("block directory does not fit the presence bits"));
        }
        columns.push(col);
    }
    let data = r.hash()?;
    let data_len = r.varint()?;
    if r.pos != r.b.len() {
        return Err(bad("trailing bytes in index"));
    }
    for col in &columns {
        if col.blocks.iter().any(|b| {
            b.offset
                .checked_add(b.len as u64)
                .is_none_or(|e| e > data_len)
        }) {
            return Err(bad("block past the data blob"));
        }
    }
    Ok(SegmentIndex {
        hash: *hash,
        nonce,
        family,
        n: n as u32,
        keys: KeyStore::Own {
            keys,
            ord_of,
            key_at,
        },
        columns: columns.into(),
        data,
        data_len,
    })
}

impl SegmentIndex {
    pub fn len(&self) -> usize {
        self.n as usize
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// The keys, ascending. Borrowed while the index holds them itself;
    /// gathered from the merged index's run otherwise.
    pub fn keys(&self) -> Cow<'_, [Hash]> {
        match &self.keys {
            KeyStore::Own { keys, .. } => Cow::Borrowed(keys),
            KeyStore::Shared { .. } => Cow::Owned(self.pairs().map(|(k, _)| k).collect()),
        }
    }

    /// Each key with its ordinal, keys ascending.
    pub fn pairs(&self) -> Box<dyn Iterator<Item = (Hash, u32)> + '_> {
        match &self.keys {
            KeyStore::Own { keys, ord_of, .. } => {
                Box::new(keys.iter().copied().zip(ord_of.iter().copied()))
            }
            KeyStore::Shared { run, base, .. } => {
                // A run is sorted by key, so the slot's places in it, sorted,
                // give its keys in order.
                let mut at: Vec<u32> = run.places(*base, self.n).to_vec();
                at.sort_unstable();
                Box::new(at.into_iter().map(|p| {
                    let e = run.entry(p);
                    (e.key, e.ord)
                }))
            }
        }
    }

    /// Whether the index holds its keys itself (not folded into a run).
    pub fn owns_keys(&self) -> bool {
        matches!(self.keys, KeyStore::Own { .. })
    }

    /// This index with its keys read from `run`, where it is `slot` and its
    /// ordinals start at `base`: the merged index calls it once a run holds
    /// every key of the segment.
    pub(crate) fn shared(&self, run: Arc<RunKeys>, slot: u32, base: u32) -> SegmentIndex {
        SegmentIndex {
            hash: self.hash,
            nonce: self.nonce,
            family: self.family,
            n: self.n,
            keys: KeyStore::Shared { run, slot, base },
            columns: self.columns.clone(),
            data: self.data,
            data_len: self.data_len,
        }
    }

    /// The run its keys are read from and its slot there, once folded.
    pub(crate) fn run_slot(&self) -> Option<(&Arc<RunKeys>, u32)> {
        match &self.keys {
            KeyStore::Own { .. } => None,
            KeyStore::Shared { run, slot, .. } => Some((run, *slot)),
        }
    }

    /// Whether its keys are read from `run` as `slot` at `base`.
    pub(crate) fn shares(&self, run: &Arc<RunKeys>, slot: u32, base: u32) -> bool {
        matches!(&self.keys, KeyStore::Shared { run: r, slot: s, base: b }
            if Arc::ptr_eq(r, run) && *s == slot && *b == base)
    }

    /// The keys with a value of `col`, ascending.
    pub fn keys_with(&self, col: u8) -> impl Iterator<Item = Hash> + '_ {
        let c = self.columns.iter().find(|c| c.id == col);
        self.pairs()
            .filter(move |(_, o)| c.is_some_and(|c| c.has(*o)))
            .map(|(k, _)| k)
    }

    /// Bit `c` for each column `c` it holds.
    pub fn column_mask(&self) -> u64 {
        self.columns.iter().fold(0, |m, c| m | 1 << c.id)
    }

    /// Whether it holds a column this binary does not know (ADR 0105: such
    /// a segment is never merged or dropped by this binary).
    pub fn has_unknown_columns(&self) -> bool {
        self.columns
            .iter()
            .any(|c| !known_column(self.family, c.id))
    }

    /// The ordinal of `key`, if the segment holds it.
    fn ord(&self, key: &Hash) -> Option<u32> {
        match &self.keys {
            KeyStore::Own { keys, ord_of, .. } => Some(ord_of[keys.binary_search(key).ok()?]),
            KeyStore::Shared { run, slot, .. } => run.ord(*slot, key),
        }
    }

    /// Where `key`'s value of `col` is, if the segment has one.
    pub fn locate(&self, key: &Hash, col: u8) -> Option<Loc> {
        let ci = self.columns.iter().position(|c| c.id == col)?;
        self.locate_ord(self.ord(key)?, ci)
    }

    /// Where the value of `col` is for the key of ordinal `ord`, if there
    /// is one: for the merged index, which knows the ordinal.
    pub fn locate_at(&self, ord: u32, col: u8) -> Option<Loc> {
        if ord >= self.n {
            return None;
        }
        let ci = self.columns.iter().position(|c| c.id == col)?;
        self.locate_ord(ord, ci)
    }

    fn locate_ord(&self, o: u32, ci: usize) -> Option<Loc> {
        let c = &self.columns[ci];
        if !c.has(o) {
            return None;
        }
        let block = c.blocks.partition_point(|b| b.first <= o) - 1;
        Some(Loc {
            ord: o,
            col: ci,
            block,
            rank: c.count(c.blocks[block].first, o),
        })
    }

    /// Whether `key` has a value of `col` here.
    pub fn has(&self, key: &Hash, col: u8) -> bool {
        self.locate(key, col).is_some()
    }

    /// The key at ordinal `o`.
    fn key_of(&self, o: u32) -> Hash {
        match &self.keys {
            KeyStore::Own { keys, key_at, .. } => keys[key_at[o as usize] as usize],
            KeyStore::Shared { run, base, .. } => {
                run.entry(run.places(*base, self.n)[o as usize]).key
            }
        }
    }

    /// Rows block `block` of column `ci` holds.
    fn block_rows(&self, ci: usize, block: usize) -> usize {
        let c = &self.columns[ci];
        let end = c.blocks.get(block + 1).map_or(self.n, |b| b.first);
        c.count(c.blocks[block].first, end)
    }

    /// Bytes held in memory, about: its keys only while it holds them
    /// itself (a run's are counted by the merged index).
    pub fn memory(&self) -> usize {
        let keys = if self.owns_keys() { self.len() * 40 } else { 0 };
        keys + self
            .columns
            .iter()
            .map(|c| c.present.len() + c.blocks.len() * 24)
            .sum::<usize>()
    }
}

/// A data blob, checked against its index.
#[derive(Clone, Debug)]
pub struct SegmentData {
    pub hash: Hash,
    ext: Vec<Hash>,
    bytes: Bytes,
}

impl SegmentData {
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

pub fn decode_data(idx: &SegmentIndex, hash: &Hash, bytes: Bytes) -> Result<SegmentData> {
    if *hash != idx.data || Hash::of_blob(&bytes) != *hash {
        return Err(bad("data address mismatch"));
    }
    if bytes.len() as u64 != idx.data_len {
        return Err(bad("data length mismatch"));
    }
    let p = prefix(DATA_KIND);
    if !bytes.starts_with(&p) {
        return Err(bad("not a data blob"));
    }
    let mut r = Reader::new(&bytes[p.len()..]);
    if r.byte()? != VERSION {
        return Err(bad("unknown data version"));
    }
    if u64::from_be_bytes(r.take(8)?.try_into().unwrap()) != idx.nonce {
        return Err(bad("data blob of another index"));
    }
    let m = r.count(32)?;
    let mut ext = Vec::with_capacity(m);
    for _ in 0..m {
        let id = r.hash()?;
        // An id in the segment before every row would be a reference,
        // never external; one that is a key here is still allowed (a
        // later ancestor), but never the row's own key (checked on read).
        ext.push(id);
    }
    let header = (p.len() + r.pos) as u64;
    for c in idx.columns.iter() {
        if c.blocks.iter().any(|b| b.offset < header) {
            return Err(bad("block inside the data header"));
        }
    }
    Ok(SegmentData {
        hash: *hash,
        ext,
        bytes,
    })
}

/// A decompressed block: its bytes and where each row lies.
#[derive(Debug)]
pub struct Block {
    raw: Vec<u8>,
    rows: Vec<(u32, u32)>,
}

impl Block {
    pub fn row(&self, rank: usize) -> Option<&[u8]> {
        let (s, e) = *self.rows.get(rank)?;
        Some(&self.raw[s as usize..e as usize])
    }

    /// Bytes held in memory, about.
    pub fn memory(&self) -> usize {
        self.raw.len() + self.rows.len() * 8 + 64
    }
}

/// Decompress block `block` of column `ci` and split it into its rows.
pub fn read_block(
    idx: &SegmentIndex,
    data: &SegmentData,
    ci: usize,
    block: usize,
) -> Result<Block> {
    let b = idx.columns[ci].blocks[block];
    let start = b.offset as usize;
    let packed = data
        .bytes
        .get(start..start + b.len as usize)
        .ok_or_else(|| bad("block past the data blob"))?;
    let raw =
        zstd::bulk::decompress(packed, b.raw as usize).map_err(|e| bad(&format!("zstd: {e}")))?;
    if raw.len() != b.raw as usize {
        return Err(bad("block length mismatch"));
    }
    let want = idx.block_rows(ci, block);
    let mut rows = Vec::with_capacity(want);
    let mut r = Reader::new(&raw);
    for _ in 0..want {
        let len = r.count(1)?;
        let s = r.pos;
        r.take(len)?;
        rows.push((s as u32, r.pos as u32));
    }
    if r.pos != raw.len() {
        return Err(bad("trailing bytes in block"));
    }
    Ok(Block { raw, rows })
}

/// The value the row of the key at `ord` had, from its encoding `row` in
/// column `col`.
pub fn row_value(
    idx: &SegmentIndex,
    data: &SegmentData,
    col: u8,
    ord: u32,
    row: &[u8],
) -> Result<Bytes> {
    let key = idx.key_of(ord);
    let column = self::family(idx.family)
        .and_then(|f| f.column(col))
        .ok_or_else(|| bad("unknown column"))?;
    let mut r = Reader::new(row);
    let mut id = |r: &mut Reader| -> Result<Hash> {
        let v = r.varint()?;
        let id = if v & 1 == 0 {
            let back = v >> 1;
            if back >= ord as u64 {
                return Err(bad("reference before the first key"));
            }
            idx.key_of(ord - 1 - back as u32)
        } else {
            *data
                .ext
                .get((v >> 1) as usize)
                .ok_or_else(|| bad("external id out of range"))?
        };
        if id == key {
            return Err(bad("a row names its own key"));
        }
        Ok(id)
    };
    let value = (column.decode)(key, &mut r, &mut id)?;
    if r.pos != row.len() {
        return Err(bad("trailing bytes in a row"));
    }
    Ok(value)
}

/// Every value in the segment: `(key, column, value)`, by column then
/// ordinal. For merges, `verify` and tests. A column this binary does not
/// know (in a family that allows them) gives no value and its blocks are not
/// parsed: a later column may frame its blocks otherwise; the index checked
/// that they lie inside the data blob, past its header.
pub fn read_all(idx: &SegmentIndex, data: &SegmentData) -> Result<Vec<(Hash, u8, Bytes)>> {
    Ok(read_all_sized(idx, data)?
        .into_iter()
        .map(|(k, c, v, _)| (k, c, v))
        .collect())
}

/// [`read_all`], each value with about the bytes of the data blob it takes:
/// its encoding's share of its block's compressed bytes (the block's
/// compression ratio applied to its raw bytes). The index alone cannot say
/// it: blocks mix values of very different sizes.
pub fn read_all_sized(
    idx: &SegmentIndex,
    data: &SegmentData,
) -> Result<Vec<(Hash, u8, Bytes, u32)>> {
    let mut out = Vec::with_capacity(idx.len() * idx.columns.len());
    for (ci, c) in idx.columns.iter().enumerate() {
        if !known_column(idx.family, c.id) {
            continue;
        }
        for bi in 0..c.blocks.len() {
            let block = read_block(idx, data, ci, bi)?;
            let end = c.blocks.get(bi + 1).map_or(idx.len() as u32, |b| b.first);
            let mut rank = 0;
            for o in c.blocks[bi].first..end {
                if !c.has(o) {
                    continue;
                }
                let row = block.row(rank).ok_or_else(|| bad("block short"))?;
                rank += 1;
                let b = c.blocks[bi];
                let size = (row.len() as u64 + 1) * u64::from(b.len) / u64::from(b.raw.max(1));
                out.push((
                    idx.key_of(o),
                    c.id,
                    row_value(idx, data, c.id, o, row)?,
                    size.min(u64::from(u32::MAX)) as u32,
                ));
            }
        }
    }
    Ok(out)
}

/// The kind column `col` of `family` holds.
pub fn column_kind(family: u8, col: u8) -> Option<&'static str> {
    self::family(family)?.column(col).map(|c| c.kind)
}

/// The family and column holding `kind`, if a segment may hold it.
pub fn kind_column(kind: &str) -> Option<(u8, u8)> {
    FAMILIES
        .iter()
        .find_map(|f| f.column_of(kind).map(|c| (f.id, c)))
}

#[cfg(test)]
mod count_tests {
    use super::*;

    /// The popcount rank is the bit-by-bit count for every span of random
    /// bitmaps, including spans within one byte and ending on a byte edge.
    #[test]
    fn count_is_the_bit_by_bit_count() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for len in [1usize, 7, 8, 9, 63, 64, 65, 200, 1000] {
            let present: Vec<u8> = (0..len.div_ceil(8))
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            let c = ColumnIndex {
                id: 0,
                present,
                blocks: vec![],
            };
            let n = len as u32;
            for from in 0..=n {
                for to in (from..=n).step_by(1 + len / 64) {
                    let slow = (from..to).filter(|&o| c.has(o)).count();
                    assert_eq!(c.count(from, to), slow, "len {len} {from}..{to}");
                }
            }
        }
    }
}

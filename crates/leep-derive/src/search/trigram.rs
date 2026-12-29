//! Trigram sets and the directory summary filter. Both encodings are
//! persisted, so changing one means a new kind name (FORMATS.md).

use std::ops::ControlFlow;

use leep_core::{Error, Hash, Result};

/// Files above this size are not indexed and not searched. Bounds the cost of
/// one index row and of one blob fetch while matching.
pub const MAX_INDEXED_BYTES: u64 = 1 << 20;

/// Three bytes as `b0 << 16 | b1 << 8 | b2`.
pub fn code(a: u8, b: u8, c: u8) -> u32 {
    (a as u32) << 16 | (b as u32) << 8 | c as u32
}

/// Whether a blob is searched: UTF-8 without NUL bytes.
pub fn is_text(data: &[u8]) -> bool {
    !data.contains(&0) && std::str::from_utf8(data).is_ok()
}

/// Sorted, deduplicated trigram codes of `data`.
pub fn extract(data: &[u8]) -> Vec<u32> {
    let mut v: Vec<u32> = data.windows(3).map(|w| code(w[0], w[1], w[2])).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Why a blob has no trigram set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// Contains NUL or is not valid UTF-8.
    Binary,
    TooLarge,
}

/// Value of `blob-trigrams-v1`, and the whole rows and keyframes of
/// `blob-trigrams-v2` (ADR 0102), which use the same encoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlobRow {
    NotIndexed(Skip),
    Trigrams(Vec<u32>),
}

const NOT_INDEXED: u8 = 0;
const INDEXED: u8 = 1;

fn put_varint(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Reads one LEB128 `u32`; rejects overlong and out-of-range encodings so a
/// value has one encoding.
fn get_varint(b: &[u8], at: &mut usize) -> Result<u32> {
    if let Some(&byte) = b.get(*at) {
        if byte < 0x80 {
            *at += 1;
            return Ok(byte as u32);
        }
    }
    let mut v = 0u32;
    for shift in (0..35).step_by(7) {
        let byte = *b
            .get(*at)
            .ok_or_else(|| Error::Encoding("truncated varint".into()))?;
        *at += 1;
        let bits = (byte & 0x7f) as u32;
        if shift == 28 && bits > 0x0f {
            return Err(Error::Encoding("varint overflows u32".into()));
        }
        v |= bits << shift;
        if byte & 0x80 == 0 {
            if byte == 0 && shift > 0 {
                return Err(Error::Encoding("overlong varint".into()));
            }
            return Ok(v);
        }
    }
    Err(Error::Encoding("varint too long".into()))
}

/// Strictly increasing values as deltas; the first is relative to zero.
fn put_deltas(out: &mut Vec<u8>, sorted: impl Iterator<Item = u32>) {
    let mut prev = 0u32;
    for (i, v) in sorted.enumerate() {
        put_varint(out, if i == 0 { v } else { v - prev });
        prev = v;
    }
}

fn get_deltas(b: &[u8], limit: u32) -> Result<Vec<u32>> {
    let mut out = Vec::with_capacity(b.len());
    let (mut at, mut prev) = (0usize, 0u32);
    while at < b.len() {
        let d = get_varint(b, &mut at)?;
        let v = if out.is_empty() {
            d
        } else if d == 0 {
            return Err(Error::Encoding("values not strictly increasing".into()));
        } else {
            prev.checked_add(d)
                .ok_or_else(|| Error::Encoding("delta overflows".into()))?
        };
        if v >= limit {
            return Err(Error::Encoding("value out of range".into()));
        }
        out.push(v);
        prev = v;
    }
    Ok(out)
}

impl BlobRow {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            BlobRow::NotIndexed(why) => vec![
                NOT_INDEXED,
                match why {
                    Skip::Binary => 1,
                    Skip::TooLarge => 2,
                },
            ],
            BlobRow::Trigrams(set) => {
                let mut out = vec![INDEXED];
                put_deltas(&mut out, set.iter().copied());
                out
            }
        }
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        match b {
            [NOT_INDEXED, 1] => Ok(BlobRow::NotIndexed(Skip::Binary)),
            [NOT_INDEXED, 2] => Ok(BlobRow::NotIndexed(Skip::TooLarge)),
            [INDEXED, rest @ ..] => Ok(BlobRow::Trigrams(get_deltas(rest, 1 << 24)?)),
            _ => Err(Error::Encoding("bad blob-trigrams row".into())),
        }
    }

    /// Compute the row for blob bytes.
    pub fn of(data: &[u8]) -> Self {
        if data.len() as u64 > MAX_INDEXED_BYTES {
            BlobRow::NotIndexed(Skip::TooLarge)
        } else if !is_text(data) {
            BlobRow::NotIndexed(Skip::Binary)
        } else {
            BlobRow::Trigrams(extract(data))
        }
    }

    /// The set a `blob-trigrams-v2` row stands for (ADR 0102): a whole or
    /// "not indexed" row as it is, a patch applied to its keyframe row.
    pub fn of_stored(row: &[u8], keyframe: Option<&[u8]>) -> Result<Self> {
        match StoredBlob::parse(row)? {
            StoredBlob::Whole(_) => BlobRow::decode(row),
            StoredBlob::Patch(p) => Ok(BlobRow::Trigrams(p.apply(blob_keyframe_of(keyframe)?)?)),
        }
    }

    /// Length of [`BlobRow::encode`]'s output, without building it.
    pub fn encoded_len(&self) -> usize {
        match self {
            BlobRow::NotIndexed(_) => 2,
            BlobRow::Trigrams(set) => 1 + deltas_len(set),
        }
    }

    /// The `blob-trigrams-v2` row for this set given the keyframe its
    /// predecessor's row is on (ADR 0102): a patch on `base` when it is
    /// shorter than the whole row and the keyframe rule allows it; else
    /// [`BlobEncoding::Keyframe`] (start a new keyframe) for a set large
    /// enough to be worth one; else the whole row. Without a base, and for a
    /// blob that is not indexed, the whole row.
    pub fn encode_after(&self, base: Option<(&Hash, &[u32])>) -> BlobEncoding {
        let (BlobRow::Trigrams(set), Some((key, bits))) = (self, base) else {
            return BlobEncoding::Whole;
        };
        let whole = self.encoded_len();
        let patch = blob_patch_on(set, key, bits);
        if patch.len() < whole && patch.len() * patch.len() <= BLOB_PATCH_BUDGET * whole {
            return BlobEncoding::Patch(patch);
        }
        if whole >= BLOB_KEYFRAME_MIN {
            BlobEncoding::Keyframe
        } else {
            BlobEncoding::Whole
        }
    }
}

/// Tag of a `blob-trigrams-v2` patch row; tags 0 and 1 are `blob-trigrams-v1`'s.
const BLOB_PATCH: u8 = 2;

/// The blob keyframe rule (ADR 0102), ADR 0094's with its own constant: a
/// patch of `p` bytes replaces a whole row of `w` bytes while `p * p <=
/// BLOB_PATCH_BUDGET * w`. The bytes per version are least when the
/// constant is twice the bytes a patch grows by per version (ADR 0037).
/// Replayed over Leep's own history (whole commits, `d` in the hundreds) the
/// best constant is 256; over small single-file edits (`d` about 15) it is
/// 32. 128 is within 14% of the best of both.
pub const BLOB_PATCH_BUDGET: usize = 128;

/// Whole rows shorter than this never start a keyframe: the keyframe and
/// the empty patch on it would cost more than writing the row whole again.
pub const BLOB_KEYFRAME_MIN: usize = 128;

/// How [`BlobRow::encode_after`] says to store a set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlobEncoding {
    /// [`BlobRow::encode`].
    Whole,
    /// A patch on the base it was given.
    Patch(Vec<u8>),
    /// A new keyframe: the whole row as the blob's
    /// `blob-trigrams-keyframe-v2` row, and the empty patch on it
    /// ([`blob_patch_on`] of the set on itself) as its `blob-trigrams-v2` row.
    Keyframe,
}

/// `set` as a patch on `base`, the keyframe of the blob `key`: the byte
/// length of the added codes' list, the codes in `set` and not in `base`,
/// then those in `base` and not in `set`, each list strictly increasing as
/// delta varints.
pub fn blob_patch_on(set: &[u32], key: &Hash, base: &[u32]) -> Vec<u8> {
    let (mut adds, mut removes) = (Vec::new(), Vec::new());
    let (mut i, mut j) = (0, 0);
    loop {
        match (set.get(i), base.get(j)) {
            (Some(a), Some(b)) if a == b => {
                i += 1;
                j += 1;
            }
            (Some(&a), Some(&b)) if a < b => {
                adds.push(a);
                i += 1;
            }
            (Some(&a), None) => {
                adds.push(a);
                i += 1;
            }
            (_, Some(&b)) => {
                removes.push(b);
                j += 1;
            }
            (None, None) => break,
        }
    }
    let mut list = Vec::new();
    put_deltas(&mut list, adds.into_iter());
    let mut out = Vec::with_capacity(1 + 32 + 5 + list.len() + 2 * removes.len());
    out.push(BLOB_PATCH);
    out.extend_from_slice(key.as_bytes());
    put_varint(&mut out, list.len() as u32);
    out.extend_from_slice(&list);
    put_deltas(&mut out, removes.into_iter());
    out
}

fn deltas_len(sorted: &[u32]) -> usize {
    let mut prev = 0u32;
    sorted
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            let n = varint_len(if i == 0 { v } else { v - prev });
            prev = v;
            n
        })
        .sum()
}

/// A `blob-trigrams-v2` row by tag.
#[derive(Clone, Copy, Debug)]
pub enum StoredBlob<'a> {
    /// A `blob-trigrams-v1` encoding, "not indexed" or the whole set.
    Whole(&'a [u8]),
    Patch(BlobPatch<'a>),
}

/// Codes added to and removed from a blob keyframe, as encoded.
#[derive(Clone, Copy, Debug)]
pub struct BlobPatch<'a> {
    /// The blob whose `blob-trigrams-keyframe-v2` row this patches.
    pub base: Hash,
    adds: &'a [u8],
    removes: &'a [u8],
}

impl<'a> StoredBlob<'a> {
    /// Splits a row by tag, without validating a whole row's values.
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        match b {
            [NOT_INDEXED | INDEXED, ..] => Ok(StoredBlob::Whole(b)),
            [BLOB_PATCH, rest @ ..] if rest.len() >= 33 => {
                let base = Hash(rest[..32].try_into().expect("32 bytes"));
                let mut at = 32;
                let n = get_varint(rest, &mut at)? as usize;
                let lists = &rest[at..];
                if n > lists.len() {
                    return Err(Error::Encoding("blob-trigrams patch list overruns".into()));
                }
                Ok(StoredBlob::Patch(BlobPatch {
                    base,
                    adds: &lists[..n],
                    removes: &lists[n..],
                }))
            }
            _ => Err(Error::Encoding("bad blob-trigrams row".into())),
        }
    }

    /// The keyframe a patch needs; `None` for a whole row.
    pub fn base(&self) -> Option<Hash> {
        match self {
            StoredBlob::Patch(p) => Some(p.base),
            StoredBlob::Whole(_) => None,
        }
    }
}

/// The keyframe row a blob patch was given, which must be a whole indexed
/// set: a patch on anything else is corrupt. Returns its encoded values.
fn blob_keyframe_of(keyframe: Option<&[u8]>) -> Result<&[u8]> {
    match keyframe {
        Some([INDEXED, rest @ ..]) => Ok(rest),
        Some(_) => Err(Error::Encoding(
            "a blob-trigrams patch's keyframe is not a whole trigram set".into(),
        )),
        None => Err(Error::Encoding(
            "a blob-trigrams patch was read without its keyframe".into(),
        )),
    }
}

impl BlobPatch<'_> {
    /// Whether both lists decode, without its keyframe: what a derived
    /// segment checks before it holds the row (ADR 0106).
    pub fn check(&self) -> Result<()> {
        get_deltas(self.adds, 1 << 24)?;
        get_deltas(self.removes, 1 << 24)?;
        Ok(())
    }

    /// The keyframe's set (its encoded values) with this patch applied.
    /// Every removed code must be in it and every added one not, so a set
    /// has one patch on a given keyframe.
    pub fn apply(&self, keyframe: &[u8]) -> Result<Vec<u32>> {
        let bad = || Error::Encoding("blob-trigrams patch does not fit its keyframe".into());
        let base = get_deltas(keyframe, 1 << 24)?;
        let adds = get_deltas(self.adds, 1 << 24)?;
        let removes = get_deltas(self.removes, 1 << 24)?;
        let mut out = Vec::with_capacity(base.len() + adds.len());
        let (mut a, mut r) = (
            adds.iter().copied().peekable(),
            removes.iter().copied().peekable(),
        );
        for &v in &base {
            while let Some(x) = a.next_if(|&x| x < v) {
                out.push(x);
            }
            if a.peek() == Some(&v) {
                return Err(bad());
            }
            match r.peek() {
                Some(&x) if x < v => return Err(bad()),
                Some(&x) if x == v => {
                    r.next();
                }
                _ => out.push(v),
            }
        }
        if r.next().is_some() {
            return Err(bad());
        }
        out.extend(a);
        Ok(out)
    }
}

/// Filter size in bits. Fixed so any two filters merge with a bitwise OR,
/// which lets a directory be summarized from its children's rows alone.
/// 64 KiB dense; about 0.1% false positives for a directory holding 20k
/// distinct trigrams and 8% for 100k.
pub const BLOOM_BITS: usize = 1 << 19;
const WORDS: usize = BLOOM_BITS / 64;
const HASHES: u32 = 3;
const DENSE: u8 = 1;
const SPARSE: u8 = 2;
const SATURATED: u8 = 3;
/// The whole of a saturated row.
pub const SATURATED_ROW: u8 = SATURATED;
const PATCH: u8 = 4;

/// A filter with more bits set than this (a quarter) is stored as one
/// marker byte instead (ADR 0094). One probe passes it at least 1.6% of the
/// time and a query's few probes far more often, so it prunes little, while
/// it costs 64 KiB per version. A parent has every bit of its children, so
/// a saturated child makes its parent saturated without reading anything.
pub const SATURATED_BITS: usize = 1 << 17;

/// The keyframe rule (ADR 0094): a patch of `p` bytes replaces a keyframe
/// of `w` bytes while `p * p <= PATCH_BUDGET * w`. A patch holds every
/// change since its keyframe, so it grows by about `d` bytes per version,
/// and the bytes per version are least when the rule's constant is `2d`
/// (ADR 0037). A land adds 100 to 300 new bit positions of two bytes each
/// to each directory on its path, so `d` is about 256.
pub const PATCH_BUDGET: usize = 512;

/// Bit positions of a trigram: splitmix64 of the code, then double hashing
/// over its two halves.
fn positions(code: u32) -> [usize; HASHES as usize] {
    let mut z = (code as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    let (h1, h2) = (z as u32, (z >> 32) as u32 | 1);
    let mut out = [0; HASHES as usize];
    for (i, p) in out.iter_mut().enumerate() {
        *p = (h1.wrapping_add((i as u32).wrapping_mul(h2)) as usize) & (BLOOM_BITS - 1);
    }
    out
}

/// Probabilistic set of trigrams: no false negatives.
#[derive(Clone, PartialEq, Eq)]
pub struct Bloom {
    words: Vec<u64>,
}

impl std::fmt::Debug for Bloom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Bloom({} bits set)", self.set_bits())
    }
}

impl Default for Bloom {
    fn default() -> Self {
        Bloom {
            words: vec![0; WORDS],
        }
    }
}

impl Bloom {
    pub fn insert(&mut self, code: u32) {
        for p in positions(code) {
            self.words[p / 64] |= 1 << (p % 64);
        }
    }

    pub fn contains(&self, code: u32) -> bool {
        positions(code)
            .iter()
            .all(|p| self.words[p / 64] >> (p % 64) & 1 == 1)
    }

    pub fn set_bits(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }

    fn set_positions(&self) -> impl Iterator<Item = u32> + '_ {
        self.words.iter().enumerate().flat_map(|(i, &w)| {
            let mut w = w;
            std::iter::from_fn(move || {
                if w == 0 {
                    return None;
                }
                let bit = w.trailing_zeros();
                w &= w - 1;
                Some(i as u32 * 64 + bit)
            })
        })
    }

    /// Dense (tag 1, then 64 KiB, bit `p` at byte `p / 8` bit `p % 8`) or, when
    /// shorter, sparse (tag 2, then the set positions as delta varints).
    pub fn encode(&self) -> Vec<u8> {
        // A sparse position costs at least one byte, so skip the attempt when
        // it cannot win.
        if self.set_bits() < WORDS * 8 {
            let mut out = vec![SPARSE];
            put_deltas(&mut out, self.set_positions());
            if out.len() < 1 + WORDS * 8 {
                return out;
            }
        }
        let mut out = Vec::with_capacity(1 + WORDS * 8);
        out.push(DENSE);
        for w in &self.words {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }

    /// Merge an encoded filter into this one.
    pub fn or_encoded(&mut self, b: &[u8]) -> Result<()> {
        match b {
            [DENSE, rest @ ..] => {
                if rest.len() != WORDS * 8 {
                    return Err(Error::Encoding("bad dense filter length".into()));
                }
                for (w, c) in self.words.iter_mut().zip(rest.chunks_exact(8)) {
                    *w |= u64::from_le_bytes(c.try_into().expect("8 bytes"));
                }
                Ok(())
            }
            [SPARSE, rest @ ..] => {
                for p in get_deltas(rest, BLOOM_BITS as u32)? {
                    self.words[p as usize / 64] |= 1 << (p % 64);
                }
                Ok(())
            }
            _ => Err(Error::Encoding("bad tree-trigrams row".into())),
        }
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        let mut f = Bloom::default();
        f.or_encoded(b)?;
        Ok(f)
    }

    /// More than [`SATURATED_BITS`] set.
    pub fn is_saturated(&self) -> bool {
        self.set_bits() > SATURATED_BITS
    }

    /// The row stored for this filter without a predecessor: the saturated
    /// marker, or the keyframe encoding ([`Bloom::encode`]).
    pub fn encode_row(&self) -> Vec<u8> {
        if self.is_saturated() {
            vec![SATURATED]
        } else {
            self.encode()
        }
    }

    /// This filter as a patch on `base`, the keyframe of the tree `key`:
    /// the positions set here and clear there, then the reverse.
    pub fn patch_on(&self, key: &Hash, base: &Bloom) -> Vec<u8> {
        let (mut adds, mut removes) = (Vec::new(), Vec::new());
        for (i, (&w, &b)) in self.words.iter().zip(&base.words).enumerate() {
            let mut diff = w ^ b;
            while diff != 0 {
                let bit = diff.trailing_zeros();
                diff &= diff - 1;
                let p = i as u32 * 64 + bit;
                if w >> bit & 1 == 1 {
                    adds.push(p);
                } else {
                    removes.push(p);
                }
            }
        }
        let mut list = Vec::new();
        put_deltas(&mut list, adds.into_iter());
        let mut out = Vec::with_capacity(1 + 32 + 5 + list.len() + 2 * removes.len());
        out.push(PATCH);
        out.extend_from_slice(key.as_bytes());
        put_varint(&mut out, list.len() as u32);
        out.extend_from_slice(&list);
        put_deltas(&mut out, removes.into_iter());
        out
    }

    /// The row for this filter given the keyframe its predecessor's chain
    /// is on, if any: the saturated marker; a patch on `base` if the
    /// keyframe rule allows it; else `None`, meaning start a new keyframe.
    pub fn encode_after(&self, base: Option<(&Hash, &Bloom)>) -> Option<Vec<u8>> {
        if self.is_saturated() {
            return Some(vec![SATURATED]);
        }
        let (key, bits) = base?;
        let patch = self.patch_on(key, bits);
        let whole = self.encoded_len();
        (patch.len() * patch.len() <= PATCH_BUDGET * whole).then_some(patch)
    }

    /// Length of [`Bloom::encode`]'s output, without building it twice.
    fn encoded_len(&self) -> usize {
        let dense = 1 + WORDS * 8;
        if self.set_bits() >= WORDS * 8 {
            return dense;
        }
        let mut n = 1;
        let mut prev = 0u32;
        for (i, p) in self.set_positions().enumerate() {
            n += varint_len(if i == 0 { p } else { p - prev });
            prev = p;
            if n >= dense {
                return dense;
            }
        }
        n
    }

    /// The filter a stored row stands for, `None` if it is saturated. A
    /// patch needs its keyframe row.
    pub fn of_row(row: &[u8], keyframe: Option<&[u8]>) -> Result<Option<Bloom>> {
        match TreeRow::parse(row)? {
            TreeRow::Saturated => Ok(None),
            TreeRow::Keyframe(k) => Bloom::decode(k).map(Some),
            TreeRow::Patch(p) => {
                let k = keyframe_of(keyframe)?;
                let mut f = Bloom::decode(k)?;
                p.apply(&mut f)?;
                Ok(Some(f))
            }
        }
    }
}

fn varint_len(v: u32) -> usize {
    match v {
        0..=0x7f => 1,
        0x80..=0x3fff => 2,
        0x4000..=0x1f_ffff => 3,
        0x20_0000..=0xfff_ffff => 4,
        _ => 5,
    }
}

/// Whether a stored row is a dense filter.
pub fn is_dense(row: &[u8]) -> bool {
    matches!(row, [DENSE, ..])
}

/// The keyframe row a patch was given, which must be a dense or sparse
/// filter: a patch on anything else is corrupt.
fn keyframe_of(keyframe: Option<&[u8]>) -> Result<&[u8]> {
    match keyframe {
        Some(k @ [DENSE | SPARSE, ..]) => Ok(k),
        Some(_) => Err(Error::Encoding(
            "a tree-trigrams patch's keyframe is not a dense or sparse filter".into(),
        )),
        None => Err(Error::Encoding(
            "a tree-trigrams patch was read without its keyframe".into(),
        )),
    }
}

/// A `tree-trigrams-v2` row by tag.
#[derive(Clone, Copy, Debug)]
pub enum TreeRow<'a> {
    /// Dense or sparse: the whole filter, tag included.
    Keyframe(&'a [u8]),
    Saturated,
    Patch(PatchRow<'a>),
}

/// Positions added to and removed from a keyframe, as encoded.
#[derive(Clone, Copy, Debug)]
pub struct PatchRow<'a> {
    /// The tree whose `tree-trigrams-keyframe-v2` row this patches.
    pub base: Hash,
    adds: &'a [u8],
    removes: &'a [u8],
}

impl<'a> TreeRow<'a> {
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        match b {
            [DENSE | SPARSE, ..] => Ok(TreeRow::Keyframe(b)),
            [SATURATED] => Ok(TreeRow::Saturated),
            [PATCH, rest @ ..] if rest.len() >= 33 => {
                let base = Hash(rest[..32].try_into().expect("32 bytes"));
                let mut at = 32;
                let n = get_varint(rest, &mut at)? as usize;
                let lists = &rest[at..];
                if n > lists.len() {
                    return Err(Error::Encoding("tree-trigrams patch list overruns".into()));
                }
                Ok(TreeRow::Patch(PatchRow {
                    base,
                    adds: &lists[..n],
                    removes: &lists[n..],
                }))
            }
            _ => Err(Error::Encoding("bad tree-trigrams row".into())),
        }
    }
}

fn misfit() -> Error {
    Error::Encoding("tree-trigrams patch does not fit its keyframe".into())
}

impl PatchRow<'_> {
    /// Whether both lists decode, without its keyframe (ADR 0106).
    pub fn check(&self) -> Result<()> {
        get_deltas(self.removes, BLOOM_BITS as u32)?;
        get_deltas(self.adds, BLOOM_BITS as u32)?;
        Ok(())
    }

    /// The error [`Bloom::of_row`] gives for this patch on `keyframe`, a
    /// stored row, if any, found without building the filter: most of what
    /// that costs is the filter's 64 KiB. Returns the bytes decoded.
    pub fn check_on(&self, keyframe: Option<&[u8]>) -> Result<usize> {
        let keyframe = keyframe_of(keyframe)?;
        let sparse = match keyframe {
            [SPARSE, rest @ ..] => Some(get_deltas(rest, BLOOM_BITS as u32)?),
            _ if keyframe.len() != 1 + WORDS * 8 => {
                return Err(Error::Encoding("bad dense filter length".into()))
            }
            _ => None,
        };
        let set = |p: u32| match &sparse {
            Some(positions) => positions.binary_search(&p).is_ok(),
            None => keyframe[1 + p as usize / 8] >> (p % 8) & 1 == 1,
        };
        let removes = get_deltas(self.removes, BLOOM_BITS as u32)?;
        if !removes.iter().all(|&p| set(p)) {
            return Err(misfit());
        }
        // The removes are applied first, so one of them may be added.
        let adds = get_deltas(self.adds, BLOOM_BITS as u32)?;
        if adds
            .iter()
            .any(|p| set(*p) && removes.binary_search(p).is_err())
        {
            return Err(misfit());
        }
        let read = sparse.map_or(0, |_| keyframe.len());
        Ok(read + self.removes.len() + self.adds.len())
    }

    /// Apply to the keyframe's filter. Every removed position must be set
    /// in it and every added one clear, so a patch has one encoding.
    pub fn apply(&self, f: &mut Bloom) -> Result<()> {
        for p in get_deltas(self.removes, BLOOM_BITS as u32)? {
            let (w, bit) = (p as usize / 64, p % 64);
            if f.words[w] >> bit & 1 == 0 {
                return Err(misfit());
            }
            f.words[w] &= !(1 << bit);
        }
        for p in get_deltas(self.adds, BLOOM_BITS as u32)? {
            let (w, bit) = (p as usize / 64, p % 64);
            if f.words[w] >> bit & 1 == 1 {
                return Err(misfit());
            }
            f.words[w] |= 1 << bit;
        }
        Ok(())
    }
}

/// The union of filters and trigrams below a directory, which stops
/// collecting once it is saturated: its parent's would be too.
pub struct Union {
    bloom: Option<Bloom>,
}

impl Default for Union {
    fn default() -> Self {
        Union {
            bloom: Some(Bloom::default()),
        }
    }
}

impl Union {
    pub fn is_saturated(&self) -> bool {
        self.bloom.is_none()
    }

    /// OR in a filter row: dense, sparse, saturated, or a patch, which is
    /// applied to `keyframe` first. A saturated union takes no more bits,
    /// but a patch that does not fit is an error there too.
    pub fn or_row(&mut self, row: &[u8], keyframe: Option<&[u8]>) -> Result<()> {
        if row == [SATURATED] {
            self.bloom = None;
        }
        if let (Some(_), [PATCH, ..]) = (&self.bloom, row) {
            match Bloom::of_row(row, keyframe)? {
                Some(f) => self.or_words(&f),
                None => self.bloom = None,
            }
            return Ok(());
        }
        match &mut self.bloom {
            Some(b) => {
                b.or_encoded(row)?;
                if b.is_saturated() {
                    self.bloom = None;
                }
                Ok(())
            }
            None => match TreeRow::parse(row)? {
                TreeRow::Patch(p) => p.check_on(keyframe).map(drop),
                _ => Ok(()),
            },
        }
    }

    fn or_words(&mut self, f: &Bloom) {
        if let Some(b) = &mut self.bloom {
            for (w, x) in b.words.iter_mut().zip(&f.words) {
                *w |= x;
            }
            if b.is_saturated() {
                self.bloom = None;
            }
        }
    }

    pub fn insert_all(&mut self, codes: impl IntoIterator<Item = u32>) {
        if let Some(b) = &mut self.bloom {
            codes.into_iter().for_each(|t| b.insert(t));
            if b.is_saturated() {
                self.bloom = None;
            }
        }
    }

    /// The filter, `None` if saturated.
    pub fn finish(self) -> Option<Bloom> {
        self.bloom.filter(|b| !b.is_saturated())
    }
}

/// The self-contained row of a filter: saturated marker for `None`.
pub fn row_of(f: Option<&Bloom>) -> Vec<u8> {
    match f {
        Some(b) => b.encode_row(),
        None => vec![SATURATED],
    }
}

/// Answers "does this row contain trigram t" for a fixed set of trigrams by
/// reading the encoded row once, without decoding it into memory. A query asks
/// the same few dozen questions of thousands of rows, so this is the hot loop
/// of an indexed search.
#[derive(Clone, Debug, Default)]
pub struct Probe {
    codes: Vec<u32>,
    /// Sorted bloom bit positions of all `codes`.
    positions: Vec<u32>,
    /// For each code, the indexes of its bits in `positions`.
    code_bits: Vec<[u32; HASHES as usize]>,
    /// For each entry of `positions`, the indexes of the codes that set it:
    /// one absent bit rules out each of them.
    position_codes: Vec<Vec<u32>>,
}

/// What a row holds of the probed trigrams.
pub struct Present<'a> {
    probe: &'a Probe,
    /// Per code for a blob row, per bit position for a tree row.
    flags: Vec<bool>,
    tree: bool,
}

/// Merge the strictly increasing delta-varint values in `b` against sorted
/// `needed`, setting `found[i]` for each present `needed[i]`.
fn find_sorted(b: &[u8], needed: &[u32], found: &mut [bool]) -> Result<()> {
    let (mut at, mut j, mut prev) = (0usize, 0usize, 0u32);
    let mut first = true;
    while at < b.len() && j < needed.len() {
        let d = get_varint(b, &mut at)?;
        let v = if first {
            d
        } else if d == 0 {
            return Err(Error::Encoding("values not strictly increasing".into()));
        } else {
            prev.checked_add(d)
                .ok_or_else(|| Error::Encoding("delta overflows".into()))?
        };
        (first, prev) = (false, v);
        while j < needed.len() && needed[j] < v {
            j += 1;
        }
        if j < needed.len() && needed[j] == v {
            found[j] = true;
            j += 1;
        }
    }
    Ok(())
}

/// [`find_sorted`] that reports each absent `needed[i]` to `absent` as soon
/// as the decoding passes it, or when the row ends before it, and stops
/// decoding when `absent` breaks. Values past the stop are never decoded, so
/// they are not validated either.
fn absent_sorted(
    b: &[u8],
    needed: &[u32],
    mut absent: impl FnMut(usize) -> ControlFlow<()>,
) -> Result<()> {
    let (mut at, mut j, mut prev) = (0usize, 0usize, 0u32);
    let mut first = true;
    while at < b.len() && j < needed.len() {
        let d = get_varint(b, &mut at)?;
        let v = if first {
            d
        } else if d == 0 {
            return Err(Error::Encoding("values not strictly increasing".into()));
        } else {
            prev.checked_add(d)
                .ok_or_else(|| Error::Encoding("delta overflows".into()))?
        };
        (first, prev) = (false, v);
        while j < needed.len() && needed[j] < v {
            if absent(j).is_break() {
                return Ok(());
            }
            j += 1;
        }
        if j < needed.len() && needed[j] == v {
            j += 1;
        }
    }
    // The row ended: every value not reached is absent.
    while j < needed.len() {
        if absent(j).is_break() {
            return Ok(());
        }
        j += 1;
    }
    Ok(())
}

impl Probe {
    pub fn new(mut codes: Vec<u32>) -> Probe {
        codes.sort_unstable();
        codes.dedup();
        let mut bits: Vec<u32> = codes
            .iter()
            .flat_map(|&c| positions(c))
            .map(|p| p as u32)
            .collect();
        bits.sort_unstable();
        bits.dedup();
        let code_bits: Vec<[u32; HASHES as usize]> = codes
            .iter()
            .map(|&c| positions(c).map(|p| positions_index(&bits, p as u32)))
            .collect();
        let mut position_codes = vec![Vec::new(); bits.len()];
        for (i, cb) in code_bits.iter().enumerate() {
            for &b in cb {
                let codes = &mut position_codes[b as usize];
                // A code's own positions may coincide.
                if codes.last() != Some(&(i as u32)) {
                    codes.push(i as u32);
                }
            }
        }
        Probe {
            codes,
            positions: bits,
            code_bits,
            position_codes,
        }
    }

    /// Codes probed, sorted and distinct; [`Probe::blob_absent`] and
    /// [`Probe::tree_absent`] name them by index in this list.
    pub fn codes(&self) -> &[u32] {
        &self.codes
    }

    /// Reports to `absent` the index of each probed code a blob row lacks,
    /// stopping when it breaks. `None` for a row that records "not indexed".
    /// A `blob-trigrams-v2` patch needs its keyframe row (ADR 0102).
    pub fn blob_absent(
        &self,
        row: &[u8],
        keyframe: Option<&[u8]>,
        mut absent: impl FnMut(usize) -> ControlFlow<()>,
    ) -> Result<Option<()>> {
        match row {
            [NOT_INDEXED, 1 | 2] => Ok(None),
            [INDEXED, rest @ ..] => absent_sorted(rest, &self.codes, absent).map(Some),
            [BLOB_PATCH, ..] => {
                for (i, has) in self
                    .blob_patch_flags(row, keyframe)?
                    .into_iter()
                    .enumerate()
                {
                    if !has && absent(i).is_break() {
                        break;
                    }
                }
                Ok(Some(()))
            }
            _ => Err(Error::Encoding("bad blob-trigrams row".into())),
        }
    }

    /// Whether each probed code is in the set a blob patch stands for: the
    /// keyframe's answers at the probed codes, with the patch's removed and
    /// added codes among them applied. Nothing else is decoded twice.
    fn blob_patch_flags(&self, row: &[u8], keyframe: Option<&[u8]>) -> Result<Vec<bool>> {
        let StoredBlob::Patch(p) = StoredBlob::parse(row)? else {
            return Err(Error::Encoding("not a blob-trigrams patch".into()));
        };
        let mut flags = vec![false; self.codes.len()];
        find_sorted(blob_keyframe_of(keyframe)?, &self.codes, &mut flags)?;
        let mut hit = vec![false; self.codes.len()];
        find_sorted(p.removes, &self.codes, &mut hit)?;
        for (f, h) in flags.iter_mut().zip(&mut hit) {
            *f &= !std::mem::take(h);
        }
        find_sorted(p.adds, &self.codes, &mut hit)?;
        for (f, h) in flags.iter_mut().zip(hit) {
            *f |= h;
        }
        Ok(flags)
    }

    /// Reports to `absent`, once each, the index of each probed code a
    /// directory filter rules out (any of its bits is clear), stopping when
    /// it breaks. A patch row needs its keyframe row; a saturated row rules
    /// nothing out.
    pub fn tree_absent(
        &self,
        row: &[u8],
        keyframe: Option<&[u8]>,
        mut absent: impl FnMut(usize) -> ControlFlow<()>,
    ) -> Result<()> {
        let mut out = vec![false; self.codes.len()];
        let mut bit_clear = |j: usize| {
            for &c in &self.position_codes[j] {
                if !std::mem::replace(&mut out[c as usize], true) {
                    absent(c as usize)?;
                }
            }
            ControlFlow::Continue(())
        };
        match row {
            [DENSE, rest @ ..] => {
                if rest.len() != WORDS * 8 {
                    return Err(Error::Encoding("bad dense filter length".into()));
                }
                for (j, &p) in self.positions.iter().enumerate() {
                    if rest[p as usize / 8] >> (p % 8) & 1 == 0 && bit_clear(j).is_break() {
                        break;
                    }
                }
                Ok(())
            }
            [SPARSE, rest @ ..] => absent_sorted(rest, &self.positions, bit_clear),
            _ => {
                let Some(flags) = self.tree_flags(row, keyframe)? else {
                    return Ok(());
                };
                for (j, set) in flags.into_iter().enumerate() {
                    if !set && bit_clear(j).is_break() {
                        break;
                    }
                }
                Ok(())
            }
        }
    }

    /// Whether each probed position is set in a filter row, `None` for a
    /// saturated row. A patch is applied to its keyframe's answers at the
    /// probed positions only.
    fn tree_flags(&self, row: &[u8], keyframe: Option<&[u8]>) -> Result<Option<Vec<bool>>> {
        let mut flags = vec![false; self.positions.len()];
        let patch = match TreeRow::parse(row)? {
            TreeRow::Saturated => return Ok(None),
            TreeRow::Keyframe(k) => {
                self.keyframe_flags(k, &mut flags)?;
                return Ok(Some(flags));
            }
            TreeRow::Patch(p) => p,
        };
        self.keyframe_flags(keyframe_of(keyframe)?, &mut flags)?;
        let mut hit = vec![false; self.positions.len()];
        find_sorted(patch.removes, &self.positions, &mut hit)?;
        for (f, h) in flags.iter_mut().zip(&mut hit) {
            *f &= !std::mem::take(h);
        }
        find_sorted(patch.adds, &self.positions, &mut hit)?;
        for (f, h) in flags.iter_mut().zip(hit) {
            *f |= h;
        }
        Ok(Some(flags))
    }

    fn keyframe_flags(&self, row: &[u8], flags: &mut [bool]) -> Result<()> {
        match row {
            [DENSE, rest @ ..] => {
                if rest.len() != WORDS * 8 {
                    return Err(Error::Encoding("bad dense filter length".into()));
                }
                for (f, &p) in flags.iter_mut().zip(&self.positions) {
                    *f = rest[p as usize / 8] >> (p % 8) & 1 == 1;
                }
                Ok(())
            }
            [SPARSE, rest @ ..] => find_sorted(rest, &self.positions, flags),
            _ => Err(Error::Encoding("bad tree-trigrams row".into())),
        }
    }

    /// `None` for a row that records "not indexed".
    pub fn blob(&self, row: &[u8]) -> Result<Option<Present<'_>>> {
        self.blob_stored(row, None)
    }

    /// [`Probe::blob`] of a `blob-trigrams-v2` row: a patch needs its
    /// keyframe row.
    pub fn blob_stored(&self, row: &[u8], keyframe: Option<&[u8]>) -> Result<Option<Present<'_>>> {
        let flags = match row {
            [NOT_INDEXED, 1 | 2] => return Ok(None),
            [INDEXED, rest @ ..] => {
                let mut flags = vec![false; self.codes.len()];
                find_sorted(rest, &self.codes, &mut flags)?;
                flags
            }
            [BLOB_PATCH, ..] => self.blob_patch_flags(row, keyframe)?,
            _ => return Err(Error::Encoding("bad blob-trigrams row".into())),
        };
        Ok(Some(Present {
            probe: self,
            flags,
            tree: false,
        }))
    }

    /// A patch row needs its keyframe row.
    pub fn tree(&self, row: &[u8], keyframe: Option<&[u8]>) -> Result<Present<'_>> {
        let flags = self
            .tree_flags(row, keyframe)?
            .unwrap_or_else(|| vec![true; self.positions.len()]);
        Ok(Present {
            probe: self,
            flags,
            tree: true,
        })
    }
}

fn positions_index(sorted: &[u32], p: u32) -> u32 {
    sorted.binary_search(&p).expect("position was collected") as u32
}

impl Present<'_> {
    /// Whether the row may contain `code`. A code that was not probed is
    /// reported present, which can only keep a file or directory in play.
    pub fn has(&self, code: u32) -> bool {
        let Ok(i) = self.probe.codes.binary_search(&code) else {
            return true;
        };
        if self.tree {
            self.probe.code_bits[i]
                .iter()
                .all(|&b| self.flags[b as usize])
        } else {
            self.flags[i]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_sorted_distinct_trigrams() {
        assert!(extract(b"").is_empty() && extract(b"ab").is_empty());
        let t = extract(b"abcabc\n");
        assert_eq!(
            t,
            [
                code(b'a', b'b', b'c'),
                code(b'b', b'c', b'\n'),
                code(b'b', b'c', b'a'),
                code(b'c', b'a', b'b'),
            ]
        );
        assert!(t.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn blob_row_golden_bytes() {
        // Tag 1, then deltas from zero: 0x616263, 0x100a7, 0x57, 0xfe01.
        let row = BlobRow::of(b"abcabc\n");
        assert_eq!(
            row.encode(),
            [0x01, 0xe3, 0xc4, 0x85, 0x03, 0xa7, 0x81, 0x04, 0x57, 0x81, 0xfc, 0x03]
        );
        assert_eq!(BlobRow::decode(&row.encode()).unwrap(), row);
        assert_eq!(BlobRow::of(b"").encode(), [0x01]);
        assert_eq!(BlobRow::of(&[b'a', 0, b'b']).encode(), [0x00, 0x01]);
        assert_eq!(BlobRow::of(&[0xff, 0xfe, b'a']).encode(), [0x00, 0x01]);
        let big = vec![b'a'; MAX_INDEXED_BYTES as usize + 1];
        assert_eq!(BlobRow::of(&big).encode(), [0x00, 0x02]);
        assert_eq!(
            BlobRow::of(&big[1..]).encode(),
            [0x01, 0xe1, 0xc2, 0x85, 0x03]
        );
    }

    #[test]
    fn blob_row_rejects_malformed_bytes() {
        for bad in [
            &[][..],
            &[0x00],
            &[0x00, 0x03],
            &[0x00, 0x01, 0x00],
            &[0x02],
            &[0x01, 0x80],                         // truncated varint
            &[0x01, 0x80, 0x00],                   // overlong
            &[0x01, 0x01, 0x00],                   // zero delta after the first
            &[0xff],                               // unknown tag
            &[0x01, 0x80, 0x80, 0x80, 0x80, 0x10], // overflows u32
            &[0x01, 0x80, 0x80, 0x80, 0x08],       // 2^24, out of range
        ] {
            assert!(BlobRow::decode(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            BlobRow::decode(&[0x01, 0x00, 0x01]).unwrap(),
            BlobRow::Trigrams(vec![0, 1])
        );
    }

    #[test]
    fn bloom_has_no_false_negatives_and_few_false_positives() {
        let mut f = Bloom::default();
        let present: Vec<u32> = (0..20_000u32)
            .map(|i| i.wrapping_mul(2_654_435_761) >> 8)
            .collect();
        for &t in &present {
            f.insert(t);
        }
        assert!(present.iter().all(|&t| f.contains(t)));
        let set: std::collections::HashSet<u32> = present.iter().copied().collect();
        let (mut fp, mut n) = (0, 0);
        for i in 0..200_000u32 {
            let t = i.wrapping_mul(40_503) & 0xff_ffff;
            if set.contains(&t) {
                continue;
            }
            n += 1;
            fp += f.contains(t) as u32;
        }
        let rate = fp as f64 / n as f64;
        assert!(rate < 0.003, "false positive rate {rate}");
    }

    #[test]
    fn bloom_positions_are_frozen() {
        // These positions are part of the persisted format.
        // Checked against an independent implementation of the documented hash.
        assert_eq!(
            positions(code(b'a', b'b', b'c')),
            [433_570, 251_069, 68_568]
        );
        assert_eq!(positions(0), [380_335, 423_400, 466_465]);
    }

    #[test]
    fn bloom_encoding_round_trips_sparse_and_dense() {
        let mut f = Bloom::default();
        assert_eq!(f.encode(), [SPARSE]);
        f.insert(1);
        let sparse = f.encode();
        assert_eq!(sparse[0], SPARSE);
        assert!(sparse.len() <= 1 + 3 * 3);
        assert_eq!(Bloom::decode(&sparse).unwrap(), f);
        for t in 0..60_000u32 {
            f.insert(t * 7);
        }
        let dense = f.encode();
        assert_eq!(dense[0], DENSE);
        assert_eq!(dense.len(), 1 + BLOOM_BITS / 8);
        assert_eq!(Bloom::decode(&dense).unwrap(), f);
    }

    /// Every `tree-trigrams-v2` tag, byte for byte (ADR 0094, FORMATS.md).
    #[test]
    fn tree_row_golden_bytes() {
        let abc = code(b'a', b'b', b'c');
        let mut k = Bloom::default();
        k.insert(abc);
        // Sparse: positions 68,568, 251,069 and 433,570 as deltas.
        let sparse = [0x02, 0xd8, 0x97, 0x04, 0xe5, 0x91, 0x0b, 0xe5, 0x91, 0x0b];
        assert_eq!(k.encode_row(), sparse);
        assert_eq!(Bloom::of_row(&sparse, None).unwrap(), Some(k.clone()));
        // Dense: the bits in place.
        let mut dense = vec![0u8; 1 + BLOOM_BITS / 8];
        dense[0] = DENSE;
        for p in positions(abc) {
            dense[1 + p / 8] |= 1 << (p % 8);
        }
        assert_eq!(Bloom::of_row(&dense, None).unwrap(), Some(k.clone()));
        // Saturated: one byte, whatever the bits.
        let mut full = Bloom::default();
        for t in 0..80_000u32 {
            full.insert(t * 13);
        }
        assert!(full.set_bits() > SATURATED_BITS);
        assert_eq!(full.encode_row(), [0x03]);
        assert_eq!(
            full.encode_after(Some((&Hash([7; 32]), &k))),
            Some(vec![0x03])
        );
        assert_eq!(Bloom::of_row(&[0x03], None).unwrap(), None);
        // Patch: the keyframe's tree, the byte length of the added
        // positions, the added positions (those of code 0), then the
        // removed ones (those of `abc`).
        let mut f = Bloom::default();
        f.insert(0);
        let mut patch = vec![0x04];
        patch.extend([7; 32]);
        patch.push(9);
        patch.extend([0xaf, 0x9b, 0x17, 0xb9, 0xd0, 0x02, 0xb9, 0xd0, 0x02]);
        patch.extend([0xd8, 0x97, 0x04, 0xe5, 0x91, 0x0b, 0xe5, 0x91, 0x0b]);
        assert_eq!(f.patch_on(&Hash([7; 32]), &k), patch);
        assert_eq!(
            Bloom::of_row(&patch, Some(&sparse)).unwrap(),
            Some(f.clone())
        );
        assert_eq!(
            Bloom::of_row(&patch, Some(&dense)).unwrap(),
            Some(f.clone())
        );
        // A patch on itself is the empty patch.
        let mut empty = vec![0x04];
        empty.extend(Hash([7; 32]).as_bytes());
        empty.push(0);
        assert_eq!(f.patch_on(&Hash([7; 32]), &f), empty);
    }

    #[test]
    fn tree_rows_reject_malformed_bytes() {
        let mut k = Bloom::default();
        k.insert(code(b'a', b'b', b'c'));
        let key = Hash([1; 32]);
        let mut f = k.clone();
        f.insert(5);
        let patch = f.patch_on(&key, &k);
        // A patch needs a dense or sparse keyframe.
        assert!(Bloom::of_row(&patch, None).is_err());
        assert!(Bloom::of_row(&patch, Some(&[0x03])).is_err());
        assert!(Bloom::of_row(&patch, Some(&patch)).is_err());
        // ... and one it fits: adding a set bit or removing a clear one is
        // corrupt.
        assert!(Bloom::of_row(&patch, Some(&f.encode())).is_err());
        let mut other = Bloom::default();
        other.insert(99);
        assert!(Bloom::of_row(&k.patch_on(&key, &other), Some(&k.encode())).is_err());
        for bad in [
            &[][..],
            &[0x03, 0x00],
            &[0x04],
            &[0x04; 33], // no list length
            &[0x05],     // unknown tag
        ] {
            assert!(TreeRow::parse(bad).is_err(), "{bad:?}");
        }
        // A list length past the end.
        let mut long = vec![0x04];
        long.extend([0; 32]);
        long.push(4);
        long.push(1);
        assert!(TreeRow::parse(&long).is_err());
        // A saturated row is not a filter to OR into a keyframe encoding.
        assert!(Bloom::decode(&[0x03]).is_err());
    }

    /// The keyframe rule: a patch replaces a keyframe of `w` bytes while it
    /// is at most `sqrt(PATCH_BUDGET * w)` bytes.
    #[test]
    fn keyframe_rule() {
        let mut k = Bloom::default();
        for t in 0..20_000u32 {
            k.insert(t * 31);
        }
        let key = Hash([2; 32]);
        let mut f = k.clone();
        let mut t = 1u32 << 23;
        let mut patches = 0;
        while let Some(row) = f.encode_after(Some((&key, &k))) {
            assert_eq!(row[0], PATCH);
            assert!(row.len() * row.len() <= PATCH_BUDGET * f.encode().len());
            assert_eq!(
                Bloom::of_row(&row, Some(&k.encode())).unwrap(),
                Some(f.clone())
            );
            patches += 1;
            for _ in 0..50 {
                f.insert(t);
                t += 1;
            }
        }
        let p = f.patch_on(&key, &k);
        assert!(p.len() * p.len() > PATCH_BUDGET * f.encode().len());
        assert!(patches > 5, "{patches} patches");
        assert_eq!(f.encode_after(None), None, "no base: a keyframe");
    }

    #[test]
    fn bloom_union_is_bitwise_or() {
        let (mut a, mut b) = (Bloom::default(), Bloom::default());
        a.insert(10);
        b.insert(20);
        let mut u = Bloom::default();
        u.or_encoded(&a.encode()).unwrap();
        u.or_encoded(&b.encode()).unwrap();
        assert!(u.contains(10) && u.contains(20) && !u.contains(30));
        assert!(Bloom::decode(&[DENSE, 0]).is_err());
        assert!(Bloom::decode(&[SPARSE, 0x80, 0x80, 0x20]).is_err()); // position >= 2^19
        assert!(Bloom::decode(&[9]).is_err());
    }

    /// Every `blob-trigrams-v2` tag, byte for byte (ADR 0102, FORMATS.md).
    /// Whole and "not indexed" rows are `blob-trigrams-v1`'s bytes.
    #[test]
    fn blob_v2_row_golden_bytes() {
        let keyframe = BlobRow::of(b"abcabc\n");
        let whole = [
            0x01, 0xe3, 0xc4, 0x85, 0x03, 0xa7, 0x81, 0x04, 0x57, 0x81, 0xfc, 0x03,
        ];
        assert_eq!(keyframe.encode(), whole);
        assert_eq!(BlobRow::of_stored(&whole, None).unwrap(), keyframe);
        assert_eq!(
            BlobRow::of_stored(&[0x00, 0x01], None).unwrap(),
            BlobRow::NotIndexed(Skip::Binary)
        );
        let BlobRow::Trigrams(base) = &keyframe else {
            unreachable!()
        };
        // Patch: the keyframe's blob, the byte length of the added codes,
        // the added codes ("bcd"), then the removed ones ("bc\n", "bca",
        // "cab"), each list as deltas from zero.
        let BlobRow::Trigrams(set) = BlobRow::of(b"abcd") else {
            unreachable!()
        };
        let mut patch = vec![0x02];
        patch.extend([7; 32]);
        patch.push(4);
        patch.extend([0xe4, 0xc6, 0x89, 0x03]);
        patch.extend([0x8a, 0xc6, 0x89, 0x03, 0x57, 0x81, 0xfc, 0x03]);
        assert_eq!(blob_patch_on(&set, &Hash([7; 32]), base), patch);
        assert_eq!(
            BlobRow::of_stored(&patch, Some(&whole)).unwrap(),
            BlobRow::Trigrams(set.clone())
        );
        // A patch on itself is the empty patch: a new keyframe's row.
        let mut empty = vec![0x02];
        empty.extend([7; 32]);
        empty.push(0);
        assert_eq!(blob_patch_on(base, &Hash([7; 32]), base), empty);
        assert_eq!(BlobRow::of_stored(&empty, Some(&whole)).unwrap(), keyframe);
    }

    #[test]
    fn blob_v2_rows_reject_malformed_bytes() {
        let BlobRow::Trigrams(base) = BlobRow::of(b"the quick brown fox") else {
            unreachable!()
        };
        let BlobRow::Trigrams(set) = BlobRow::of(b"the quick red fox") else {
            unreachable!()
        };
        let key = Hash([1; 32]);
        let keyframe = BlobRow::Trigrams(base.clone()).encode();
        let patch = blob_patch_on(&set, &key, &base);
        // A patch needs a whole indexed keyframe ...
        assert!(BlobRow::of_stored(&patch, None).is_err());
        assert!(BlobRow::of_stored(&patch, Some(&[0x00, 0x01])).is_err());
        assert!(BlobRow::of_stored(&patch, Some(&patch)).is_err());
        // ... that it fits: adding a code there or removing one absent is
        // corrupt.
        let other = BlobRow::Trigrams(set.clone()).encode();
        assert!(BlobRow::of_stored(&patch, Some(&other)).is_err());
        assert!(BlobRow::of_stored(&blob_patch_on(&base, &key, &[1, 2]), Some(&keyframe)).is_err());
        for bad in [
            &[][..],
            &[0x02],
            &[0x02; 33], // no list length
            &[0x03],     // unknown tag
            &[0x00, 0x03],
        ] {
            assert!(BlobRow::of_stored(bad, Some(&keyframe)).is_err(), "{bad:?}");
        }
        let mut long = vec![0x02];
        long.extend([0; 32]);
        long.push(4);
        long.push(1);
        assert!(StoredBlob::parse(&long).is_err());
        // An older reader refuses a patch rather than misreading it.
        assert!(BlobRow::decode(&patch).is_err());
    }

    /// The blob keyframe rule: a patch replaces a whole row of `w` bytes
    /// while it is shorter and at most `sqrt(BLOB_PATCH_BUDGET * w)` bytes;
    /// then a new keyframe, or the whole row for a small set.
    #[test]
    fn blob_keyframe_rule() {
        let base: Vec<u32> = (0..2_000u32).map(|i| i * 4_001).collect();
        let key = Hash([2; 32]);
        let mut set = base.clone();
        let mut next = 1u32;
        let mut patches = 0;
        loop {
            let row = BlobRow::Trigrams(set.clone());
            match row.encode_after(Some((&key, &base))) {
                BlobEncoding::Patch(p) => {
                    assert!(p.len() * p.len() <= BLOB_PATCH_BUDGET * row.encoded_len());
                    let keyframe = BlobRow::Trigrams(base.clone()).encode();
                    assert_eq!(BlobRow::of_stored(&p, Some(&keyframe)).unwrap(), row);
                    patches += 1;
                }
                BlobEncoding::Keyframe => break,
                BlobEncoding::Whole => panic!("a large set starts a keyframe"),
            }
            for _ in 0..10 {
                set.push(next);
                next += 4_001;
            }
            set.sort_unstable();
            set.dedup();
        }
        assert!(patches > 5, "{patches} patches");
        let row = BlobRow::Trigrams(set);
        assert_eq!(
            row.encode_after(None),
            BlobEncoding::Whole,
            "no base: whole"
        );
        assert_eq!(
            BlobRow::NotIndexed(Skip::Binary).encode_after(Some((&key, &base))),
            BlobEncoding::Whole
        );
        // A small set is cheaper whole than as a keyframe and empty patch.
        let small = BlobRow::Trigrams(vec![5, 6]);
        assert_eq!(small.encode_after(Some((&key, &base))), BlobEncoding::Whole);
        assert_eq!(small.encoded_len(), small.encode().len());
    }

    /// A patch is checked against its keyframe, without building the filter,
    /// exactly as applying it would: random patches on dense and on sparse
    /// keyframes, whole and damaged. A saturated union gives the same error.
    #[test]
    fn checking_a_tree_patch_agrees_with_applying_it() {
        let mut state = 48u64;
        let mut below = |n: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % n
        };
        let key = Hash::of_blob(b"base");
        let (mut fit, mut misfits, mut broken) = (0, 0, 0);
        for case in 0..900 {
            let fill = [20, 3_000, 90_000][case % 3];
            let mut base = Bloom::default();
            for _ in 0..fill {
                let p = below(BLOOM_BITS);
                base.words[p / 64] |= 1 << (p % 64);
            }
            let mut f = base.clone();
            for _ in 0..below(200) {
                let p = below(BLOOM_BITS);
                f.words[p / 64] ^= 1 << (p % 64);
            }
            let mut row = f.patch_on(&key, &base);
            let mut keyframe = base.encode();
            assert_eq!(keyframe[0], if fill == 90_000 { DENSE } else { SPARSE });
            let damaged = match case / 3 % 5 {
                0 => None,
                1 => {
                    keyframe = Bloom::default().encode();
                    None
                }
                2 => {
                    keyframe.truncate(1 + below(keyframe.len() - 1));
                    None
                }
                3 => Some((&mut keyframe, 1)),
                _ => Some((&mut row, 33)),
            };
            if let Some((bytes, from)) = damaged {
                let i = from + below(bytes.len() - from);
                bytes[i] ^= 1 << below(8);
            }
            let text = |r: Result<()>| r.map_err(|e| e.to_string());
            let want = text(Bloom::of_row(&row, Some(&keyframe)).map(drop));
            let got = match TreeRow::parse(&row) {
                Ok(TreeRow::Patch(p)) => p.check_on(Some(&keyframe)).map(drop),
                Ok(_) => panic!("still a patch"),
                Err(e) => Err(e),
            };
            assert_eq!(text(got), want, "case {case}");
            let mut full = Union { bloom: None };
            let merged = full.or_row(&row, Some(&keyframe));
            assert_eq!(text(merged), want, "case {case}, saturated");
            assert!(full.is_saturated());
            match want {
                Ok(()) => fit += 1,
                Err(e) if e == misfit().to_string() => misfits += 1,
                Err(_) => broken += 1,
            }
        }
        assert!(
            fit > 100 && misfits > 100 && broken > 100,
            "{fit} fit, {misfits} do not, {broken} do not decode"
        );
        // One that removes a position and adds it again is taken by both.
        let mut base = Bloom::default();
        base.words[0] = 1;
        let mut twice = Bloom::default().patch_on(&key, &base);
        twice.splice(33..34, [1, 0]);
        let TreeRow::Patch(p) = TreeRow::parse(&twice).unwrap() else {
            panic!("a patch")
        };
        assert!(Bloom::of_row(&twice, Some(&base.encode())).unwrap() == Some(base.clone()));
        p.check_on(Some(&base.encode())).unwrap();
        assert!(p.check_on(None).is_err());
        assert!(p.check_on(Some(&[SATURATED])).is_err());
    }

    /// A probe of a patch answers what a probe of the whole row it stands
    /// for answers.
    #[test]
    fn probe_of_blob_patch_agrees_with_whole_row() {
        let old = b"fn main() {\n    println!(\"hello\");\n}\n";
        let new = b"fn main() {\n    eprintln!(\"goodbye\");\n}\n";
        let (BlobRow::Trigrams(base), BlobRow::Trigrams(set)) =
            (BlobRow::of(old), BlobRow::of(new))
        else {
            unreachable!()
        };
        let keyframe = BlobRow::Trigrams(base.clone()).encode();
        let patch = blob_patch_on(&set, &Hash([3; 32]), &base);
        let whole = BlobRow::Trigrams(set.clone()).encode();
        let mut codes = extract(b"println goodbye hello eprintln zzzq main");
        codes.extend([0, 1 << 23]);
        let probe = Probe::new(codes.clone());
        let a = probe.blob_stored(&patch, Some(&keyframe)).unwrap().unwrap();
        let b = probe.blob(&whole).unwrap().unwrap();
        for c in codes {
            assert_eq!(a.has(c), b.has(c), "{c:x}");
            assert_eq!(a.has(c), set.binary_search(&c).is_ok(), "{c:x}");
        }
        let mut seen_patch = Vec::new();
        probe
            .blob_absent(&patch, Some(&keyframe), |i| {
                seen_patch.push(i);
                ControlFlow::Continue(())
            })
            .unwrap();
        let mut seen_whole = Vec::new();
        probe
            .blob_absent(&whole, None, |i| {
                seen_whole.push(i);
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(seen_patch, seen_whole);
        assert!(probe.blob_stored(&patch, None).is_err());
    }

    #[test]
    fn probe_agrees_with_decoding() {
        let text = b"the quick brown fox\njumps over the lazy dog\n";
        let set = extract(text);
        let row = BlobRow::Trigrams(set.clone()).encode();
        let mut bloom = Bloom::default();
        for &t in &set {
            bloom.insert(t);
        }
        let sparse = bloom.encode();
        assert_eq!(sparse[0], SPARSE);
        for t in 0..60_000u32 {
            bloom.insert(t * 7);
        }
        let dense = bloom.encode();
        assert_eq!(dense[0], DENSE);

        let asked: Vec<u32> = [&b"the"[..], b"fox", b"zzz", b"qqq", b"azy", b"dog", b"\n"]
            .iter()
            .filter(|s| s.len() == 3)
            .map(|s| code(s[0], s[1], s[2]))
            .chain([0, 0xff_ffff, 7, 14])
            .collect();
        let probe = Probe::new(asked.clone());
        let by_blob = probe.blob(&row).unwrap().unwrap();
        let by_sparse = probe.tree(&sparse, None).unwrap();
        let by_dense = probe.tree(&dense, None).unwrap();
        let sparse_bloom = Bloom::decode(&sparse).unwrap();
        let dense_bloom = Bloom::decode(&dense).unwrap();
        for &c in &asked {
            assert_eq!(by_blob.has(c), set.binary_search(&c).is_ok(), "{c:x}");
            assert_eq!(by_sparse.has(c), sparse_bloom.contains(c), "{c:x}");
            assert_eq!(by_dense.has(c), dense_bloom.contains(c), "{c:x}");
        }
        // Codes nobody asked about stay in play.
        assert!(by_blob.has(code(b'x', b'y', b'z')));
        assert!(probe
            .blob(&BlobRow::NotIndexed(Skip::Binary).encode())
            .unwrap()
            .is_none());
        assert!(probe.blob(&[INDEXED, 0x01, 0x00]).is_err());
        assert!(probe.tree(&[DENSE], None).is_err());
        assert!(probe.blob(&[9]).is_err());
    }

    mod early_stop {
        use super::*;
        use crate::search::plan::{Compiled, Expr, Gate};

        /// Seeded so a failure reproduces; the case number is in the message.
        struct Lcg(u64);

        impl Lcg {
            fn next(&mut self) -> u64 {
                self.0 = self
                    .0
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                self.0 >> 33
            }

            fn below(&mut self, n: usize) -> usize {
                self.next() as usize % n
            }

            fn chance(&mut self, percent: usize) -> bool {
                self.below(100) < percent
            }
        }

        /// Codes for expressions: random ones, the ends of the range, and
        /// pairs that share a bloom position, so one clear bit rules out
        /// several codes at once.
        fn pool(rng: &mut Lcg) -> Vec<u32> {
            let mut by_pos: std::collections::HashMap<usize, u32> = Default::default();
            let mut shared = Vec::new();
            for c in 0..400_000u32 {
                for p in positions(c) {
                    if let Some(&other) = by_pos.get(&p) {
                        if other != c {
                            shared.extend([other, c]);
                        }
                    }
                    by_pos.insert(p, c);
                }
                if shared.len() >= 40 {
                    break;
                }
            }
            assert!(shared.len() >= 40, "found codes sharing positions");
            let mut pool: Vec<u32> = (0..40).map(|_| rng.below(1 << 24) as u32).collect();
            pool.extend([0, 1, 2, 0xff_fffe, 0xff_ffff]);
            pool.extend(shared);
            pool
        }

        fn expr(rng: &mut Lcg, pool: &[u32], depth: usize) -> Expr {
            let leaf = depth == 0 || rng.chance(30);
            if leaf {
                return if rng.chance(5) {
                    Expr::True
                } else {
                    Expr::Tri(pool[rng.below(pool.len())])
                };
            }
            // Empty `And` and `Or` included: `Expr::eval` gives them meaning
            // even though the planner never builds them.
            let kids = (0..rng.below(5))
                .map(|_| expr(rng, pool, depth - 1))
                .collect();
            if rng.chance(50) {
                Expr::And(kids)
            } else {
                Expr::Or(kids)
            }
        }

        /// A sparse delta-varint row (blob or tree) over `values`.
        fn sparse(tag: u8, values: &std::collections::BTreeSet<u32>) -> Vec<u8> {
            let mut out = vec![tag];
            put_deltas(&mut out, values.iter().copied());
            out
        }

        /// A dense filter with about three bits in four set.
        fn busy(rng: &mut Lcg) -> Vec<u8> {
            let mut out = vec![DENSE];
            out.extend((0..WORDS * 8).map(|_| (rng.next() | rng.next() >> 8) as u8));
            out
        }

        fn dense(values: &std::collections::BTreeSet<u32>) -> Vec<u8> {
            let mut out = vec![0u8; 1 + WORDS * 8];
            out[0] = DENSE;
            for &p in values {
                out[1 + p as usize / 8] |= 1 << (p % 8);
            }
            out
        }

        /// Values of a row: each needed value with probability `keep`, plus
        /// noise, all below `cap` (a short row ends before the larger
        /// needed values).
        fn row_values(
            rng: &mut Lcg,
            needed: &[u32],
            keep: usize,
            noise: usize,
            limit: u32,
            cap: u32,
        ) -> std::collections::BTreeSet<u32> {
            let mut v: std::collections::BTreeSet<u32> = needed
                .iter()
                .copied()
                .filter(|_| rng.chance(keep))
                .collect();
            v.extend((0..noise).map(|_| rng.below(limit as usize) as u32));
            v.retain(|&x| x < cap);
            v
        }

        fn full_tree(expr: &Expr, probe: &Probe, row: &[u8]) -> bool {
            let present = probe.tree(row, None).unwrap();
            expr.eval(&|t| present.has(t))
        }

        /// `row` (a whole filter) as a patch on a keyframe that shares about
        /// half its probed positions, and the keyframe.
        fn as_patch(rng: &mut Lcg, probe: &Probe, row: &[u8]) -> (Vec<u8>, Vec<u8>) {
            let f = Bloom::decode(row).unwrap();
            let kept = row_values(rng, &probe.positions, 50, 30, BLOOM_BITS as u32, u32::MAX);
            let mut k = Bloom::default();
            for p in kept {
                k.words[p as usize / 64] |= 1 << (p % 64);
            }
            let key = Hash::of_blob(b"keyframe");
            (f.patch_on(&key, &k), k.encode())
        }

        fn full_blob(expr: &Expr, probe: &Probe, row: &[u8]) -> Option<bool> {
            let present = probe.blob(row).unwrap()?;
            Some(expr.eval(&|t| present.has(t)))
        }

        /// One expression against many rows of each shape.
        fn check(rng: &mut Lcg, busy: &[u8], case: usize, e: &Expr) {
            let probe = Probe::new(e.trigrams());
            let gate = Gate::new(e, &probe);
            for r in 0..12 {
                let keep = [0, 50, 90, 100][r % 4];
                let cap = if r % 3 == 0 {
                    rng.below(BLOOM_BITS) as u32
                } else {
                    u32::MAX
                };
                let pos = row_values(rng, &probe.positions, keep, 20, BLOOM_BITS as u32, cap);
                for row in [sparse(SPARSE, &pos), dense(&pos)] {
                    let want = full_tree(e, &probe, &row);
                    assert_eq!(
                        gate.tree(&probe, &row, None).unwrap(),
                        want,
                        "case {case} row {r} tag {}: {e:?}",
                        row[0]
                    );
                    let (patch, keyframe) = as_patch(rng, &probe, &row);
                    assert_eq!(
                        gate.tree(&probe, &patch, Some(&keyframe)).unwrap(),
                        want,
                        "case {case} row {r} patch: {e:?}"
                    );
                    assert_eq!(
                        probe.tree(&patch, Some(&keyframe)).unwrap().has(0),
                        probe.tree(&row, None).unwrap().has(0)
                    );
                }
                // A saturated row admits whatever any filter could.
                assert_eq!(
                    gate.tree(&probe, &[SATURATED], None).unwrap(),
                    e.eval(&|_| true),
                    "case {case} saturated: {e:?}"
                );
                // A dense row with most bits set, like a large directory.
                let mut row = busy.to_vec();
                for &p in &probe.positions {
                    let bit = 1 << (p % 8);
                    if rng.chance(keep) {
                        row[1 + p as usize / 8] |= bit;
                    } else {
                        row[1 + p as usize / 8] &= !bit;
                    }
                }
                assert_eq!(
                    gate.tree(&probe, &row, None).unwrap(),
                    full_tree(e, &probe, &row),
                    "case {case} row {r} busy: {e:?}"
                );
                let cap = if r % 3 == 0 {
                    rng.below(1 << 24) as u32
                } else {
                    u32::MAX
                };
                let codes = row_values(rng, &probe.codes, keep, 20, 1 << 24, cap);
                let row = sparse(INDEXED, &codes);
                assert_eq!(
                    gate.blob(&probe, &row, None).unwrap(),
                    full_blob(e, &probe, &row),
                    "case {case} row {r} blob: {e:?}"
                );
            }
            // Empty rows: every needed value is absent.
            assert_eq!(
                gate.blob(&probe, &[INDEXED], None).unwrap(),
                full_blob(e, &probe, &[INDEXED])
            );
            assert_eq!(
                gate.tree(&probe, &[SPARSE], None).unwrap(),
                full_tree(e, &probe, &[SPARSE])
            );
            assert_eq!(
                gate.blob(&probe, &BlobRow::NotIndexed(Skip::Binary).encode(), None)
                    .unwrap(),
                None
            );
        }

        #[test]
        fn early_stop_agrees_with_full_evaluation() {
            let mut rng = Lcg(0x5eed);
            let busy = busy(&mut rng);
            let pool = pool(&mut rng);
            for case in 0..600 {
                let e = expr(&mut rng, &pool, 4);
                check(&mut rng, &busy, case, &e);
            }
        }

        /// What `limited()` can leave of a case-insensitive query: one
        /// conjunct, an `Or` of up to 8 * 8 * 8 spellings.
        #[test]
        fn early_stop_agrees_on_wide_case_insensitive_requirements() {
            let mut rng = Lcg(0x1ca5e);
            let busy = busy(&mut rng);
            for case in 0..20 {
                let alts: Vec<Expr> = (0..512)
                    .map(|_| Expr::Tri(rng.below(1 << 24) as u32))
                    .collect();
                let e = if case % 2 == 0 {
                    Expr::And(vec![Expr::Or(alts)])
                } else {
                    Expr::And(vec![
                        Expr::Or(alts[..256].to_vec()),
                        Expr::Or(alts[256..].to_vec()),
                    ])
                };
                check(&mut rng, &busy, case, &e);
            }
        }

        /// The planner's own case-insensitive requirements, against rows of
        /// text in mixed case.
        #[test]
        fn early_stop_agrees_on_case_insensitive_queries() {
            let mut rng = Lcg(7);
            let busy = busy(&mut rng);
            let words = [
                "Hello",
                "kitten",
                "STATUS",
                "θιθκσ",
                "Ωμέγα",
                "ſtraße",
                "handler_05_123_",
            ];
            for (case, w) in words.iter().enumerate() {
                let c = Compiled::new(w, false, true).unwrap();
                check(&mut rng, &busy, case, &c.required);
                let texts = [
                    w.to_string(),
                    w.to_uppercase(),
                    w.to_lowercase(),
                    format!("x {} y", w.chars().rev().collect::<String>()),
                    "unrelated text".to_string(),
                ];
                for text in texts {
                    let set = extract(text.as_bytes());
                    let mut bloom = Bloom::default();
                    set.iter().for_each(|&t| bloom.insert(t));
                    let tree = bloom.encode();
                    let blob = BlobRow::Trigrams(set).encode();
                    assert_eq!(
                        c.admits_tree(&tree, None).unwrap(),
                        full_tree(&c.required, &c.probe, &tree),
                        "{w:?} in {text:?}"
                    );
                    assert_eq!(
                        c.admits_blob(&blob).unwrap(),
                        full_blob(&c.required, &c.probe, &blob),
                        "{w:?} in {text:?}"
                    );
                }
            }
        }

        /// Stopping early skips the rest of the row, so a corrupt tail past
        /// the deciding value no longer fails the probe (verify finds it).
        #[test]
        fn early_stop_does_not_read_past_the_decision() {
            let (a, z) = (code(b'a', b'a', b'a'), code(b'z', b'z', b'z'));
            // `a` is absent, then a varint is cut off before `z` is reached.
            let mut corrupt = vec![INDEXED];
            put_deltas(&mut corrupt, [a + 1].into_iter());
            corrupt.push(0x80);
            let both = Expr::And(vec![Expr::Tri(a), Expr::Tri(z)]);
            let either = Expr::Or(vec![Expr::Tri(a), Expr::Tri(z)]);
            let probe = Probe::new(both.trigrams());
            assert!(probe.blob(&corrupt).is_err());
            assert_eq!(
                Gate::new(&both, &probe)
                    .blob(&probe, &corrupt, None)
                    .unwrap(),
                Some(false),
                "decided by the prefix"
            );
            assert!(
                Gate::new(&either, &probe)
                    .blob(&probe, &corrupt, None)
                    .is_err(),
                "not decided by the prefix"
            );
        }
    }
}

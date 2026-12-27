//! The body of a `POST /v1/blobs/batch` answer (ADR 0111): many blobs in one
//! response, so a cold checkout waits on a few round trips instead of one
//! per file. A `POST /v1/blobs/upload` body (ADR 0134) is the same framing
//! with blob records only, read with [`decode_upload`].
//!
//! The answer is a version byte, then records, then an end record:
//!
//! - `0x01` blob: the 32-byte hash, the length as a big-endian `u64`, then
//!   that many bytes;
//! - `0x02` missing: the 32-byte hash of a blob the server does not have;
//! - `0x00` end: the number of records before it, as a big-endian `u32`.
//!
//! Version 2 (ADR 0148) is version 1 plus one record, sent only to a client
//! that asked for `zstd` in [`crate::api::BlobBatchRequest::encodings`]:
//!
//! - `0x03` zstd: the 32-byte hash, the blob's length as a big-endian `u64`,
//!   the frame's length as a big-endian `u64`, then that one zstd frame,
//!   which unpacks to exactly the blob ([`unpack`]).
//!
//! Nothing may follow the end record. Records come in the order the hashes
//! were asked for, each hash at most once; a hash the answer leaves out was
//! not reached within the answer's byte budget and may be asked for again.
//! The decoder checks framing only: a client must check that each blob's
//! bytes hash to its hash ([`Hash::of_blob`]) and that it asked for it, and
//! keep nothing else.

use crate::{Error, Hash, Result};

/// The format of uploads and of answers without zstd records.
pub const VERSION: u8 = 1;

/// The format of answers that may hold zstd records (ADR 0148).
pub const VERSION_ZSTD: u8 = 2;

const TAG_END: u8 = 0;
const TAG_BLOB: u8 = 1;
const TAG_MISSING: u8 = 2;
const TAG_ZSTD: u8 = 3;

/// Bytes a blob record adds to an answer besides the blob itself.
pub const BLOB_OVERHEAD: usize = 1 + 32 + 8;

/// Bytes a zstd record adds to an answer besides its frame.
pub const ZSTD_OVERHEAD: usize = 1 + 32 + 8 + 8;

/// The zstd level [`pack`] uses: the fastest, since it runs per answer.
pub const ZSTD_LEVEL: i32 = 1;

/// Blobs shorter than this are sent as they are: a frame and its record
/// would save next to nothing.
pub const ZSTD_MIN_LEN: usize = 128;

/// The largest window a zstd record's frame may need, as a power of two:
/// 8 MiB. [`unpack`] refuses a frame that asks for more, so a small frame
/// cannot make the client allocate the decoder's default of 128 MiB.
/// [`pack`] at [`ZSTD_LEVEL`] stays far below it, whatever the blob's size.
pub const ZSTD_WINDOW_LOG_MAX: u32 = 23;

/// One record of an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry<'a> {
    /// A blob's bytes as the server sent them, not yet verified.
    Blob(Hash, &'a [u8]),
    /// The server does not have this blob.
    Missing(Hash),
    /// A blob as one zstd frame, with the length it says it unpacks to;
    /// neither checked yet ([`unpack`]).
    Zstd(Hash, u64, &'a [u8]),
}

impl Entry<'_> {
    pub fn hash(&self) -> &Hash {
        match self {
            Entry::Blob(h, _) | Entry::Missing(h) | Entry::Zstd(h, _, _) => h,
        }
    }
}

/// Builds an answer record by record.
#[derive(Debug)]
pub struct Encoder {
    buf: Vec<u8>,
    records: u32,
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Encoder {
    pub fn new() -> Self {
        Encoder {
            buf: vec![VERSION],
            records: 0,
        }
    }

    /// An answer in [`VERSION_ZSTD`], which may hold [`Encoder::zstd`]
    /// records: only for a client that asked for them.
    pub fn with_zstd() -> Self {
        Encoder {
            buf: vec![VERSION_ZSTD],
            records: 0,
        }
    }

    /// Bytes written so far, the end record left out.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records == 0
    }

    pub fn blob(&mut self, hash: &Hash, data: &[u8]) {
        self.buf.reserve(BLOB_OVERHEAD + data.len());
        self.buf.push(TAG_BLOB);
        self.buf.extend_from_slice(hash.as_bytes());
        self.buf
            .extend_from_slice(&(data.len() as u64).to_be_bytes());
        self.buf.extend_from_slice(data);
        self.records += 1;
    }

    pub fn missing(&mut self, hash: &Hash) {
        self.buf.push(TAG_MISSING);
        self.buf.extend_from_slice(hash.as_bytes());
        self.records += 1;
    }

    /// A blob of `len` bytes as `frame`, from [`pack`]. Only in an answer
    /// begun with [`Encoder::with_zstd`].
    pub fn zstd(&mut self, hash: &Hash, len: u64, frame: &[u8]) {
        assert_eq!(
            self.buf[0], VERSION_ZSTD,
            "a zstd record in a version 1 answer"
        );
        self.buf.reserve(ZSTD_OVERHEAD + frame.len());
        self.buf.push(TAG_ZSTD);
        self.buf.extend_from_slice(hash.as_bytes());
        self.buf.extend_from_slice(&len.to_be_bytes());
        self.buf
            .extend_from_slice(&(frame.len() as u64).to_be_bytes());
        self.buf.extend_from_slice(frame);
        self.records += 1;
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.buf.push(TAG_END);
        self.buf.extend_from_slice(&self.records.to_be_bytes());
        self.buf
    }
}

/// The records of an answer, in order. Any framing fault (another version,
/// an unknown tag, a cut record, a wrong count, bytes after the end, a hash
/// twice) is [`Error::Invalid`]: an answer is taken whole or not at all.
pub fn decode(bytes: &[u8]) -> Result<Vec<Entry<'_>>> {
    let bad = |what: &str| Error::Invalid(format!("blob batch answer: {what}"));
    let (&version, mut rest) = bytes.split_first().ok_or_else(|| bad("empty"))?;
    if version != VERSION && version != VERSION_ZSTD {
        return Err(bad(&format!("unknown version {version}")));
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    loop {
        let (&tag, after) = rest.split_first().ok_or_else(|| bad("no end record"))?;
        rest = after;
        let entry = match tag {
            TAG_ZSTD if version == VERSION_ZSTD => {
                let (h, after) = take::<32>(rest).ok_or_else(|| bad("cut zstd record"))?;
                let (len, after) = take::<8>(after).ok_or_else(|| bad("cut zstd record"))?;
                let (n, after) = take::<8>(after).ok_or_else(|| bad("cut zstd record"))?;
                let n = usize::try_from(u64::from_be_bytes(n))
                    .ok()
                    .filter(|&n| n <= after.len())
                    .ok_or_else(|| bad("cut zstd record"))?;
                let (frame, after) = after.split_at(n);
                rest = after;
                Entry::Zstd(Hash(h), u64::from_be_bytes(len), frame)
            }
            TAG_END => {
                let (count, after) = take::<4>(rest).ok_or_else(|| bad("cut end record"))?;
                if !after.is_empty() {
                    return Err(bad("bytes after the end record"));
                }
                if u32::from_be_bytes(count) as usize != out.len() {
                    return Err(bad("record count does not match"));
                }
                return Ok(out);
            }
            TAG_BLOB => {
                let (h, after) = take::<32>(rest).ok_or_else(|| bad("cut blob record"))?;
                let (len, after) = take::<8>(after).ok_or_else(|| bad("cut blob record"))?;
                let len = usize::try_from(u64::from_be_bytes(len))
                    .ok()
                    .filter(|&n| n <= after.len())
                    .ok_or_else(|| bad("cut blob record"))?;
                let (data, after) = after.split_at(len);
                rest = after;
                Entry::Blob(Hash(h), data)
            }
            TAG_MISSING => {
                let (h, after) = take::<32>(rest).ok_or_else(|| bad("cut missing record"))?;
                rest = after;
                Entry::Missing(Hash(h))
            }
            t => return Err(bad(&format!("unknown record tag {t}"))),
        };
        if !seen.insert(*entry.hash()) {
            return Err(bad(&format!("{} answered twice", entry.hash())));
        }
        out.push(entry);
    }
}

/// [`decode`] for an answer that arrives in pieces: each record is handed
/// on once it is whole, so an answer cut short keeps the records before
/// the cut. The faults [`decode`] refuses are refused here too, at the
/// piece where they show; a missing end shows only at [`Decoder::finish`].
/// Nothing is allocated ahead of the bytes that came.
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
    /// The answer's version byte, once it came; 0 before.
    version: u8,
    began: bool,
    ended: bool,
    records: u32,
    seen: std::collections::HashSet<Hash>,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take the next piece of the answer, and call `on` with each record
    /// it completes, in order.
    pub fn feed(
        &mut self,
        piece: &[u8],
        on: &mut dyn FnMut(Entry<'_>) -> Result<()>,
    ) -> Result<()> {
        let bad = |what: &str| Error::Invalid(format!("blob batch answer: {what}"));
        if self.ended {
            return match piece.is_empty() {
                true => Ok(()),
                false => Err(bad("bytes after the end record")),
            };
        }
        self.buf.extend_from_slice(piece);
        let mut at = 0;
        loop {
            let rest = &self.buf[at..];
            if !self.began {
                let Some(&version) = rest.first() else { break };
                if version != VERSION && version != VERSION_ZSTD {
                    return Err(bad(&format!("unknown version {version}")));
                }
                self.version = version;
                self.began = true;
                at += 1;
                continue;
            }
            let Some(&tag) = rest.first() else { break };
            let (entry, used) = match tag {
                TAG_END => {
                    let Some((count, after)) = take::<4>(&rest[1..]) else {
                        break;
                    };
                    if !after.is_empty() {
                        return Err(bad("bytes after the end record"));
                    }
                    if u32::from_be_bytes(count) != self.records {
                        return Err(bad("record count does not match"));
                    }
                    self.ended = true;
                    self.buf = Vec::new();
                    return Ok(());
                }
                TAG_BLOB => {
                    let Some((h, after)) = take::<32>(&rest[1..]) else {
                        break;
                    };
                    let Some((len, after)) = take::<8>(after) else {
                        break;
                    };
                    let Some(len) = usize::try_from(u64::from_be_bytes(len))
                        .ok()
                        .filter(|&n| n <= after.len())
                    else {
                        break;
                    };
                    (Entry::Blob(Hash(h), &after[..len]), 1 + 32 + 8 + len)
                }
                TAG_MISSING => {
                    let Some((h, _)) = take::<32>(&rest[1..]) else {
                        break;
                    };
                    (Entry::Missing(Hash(h)), 1 + 32)
                }
                TAG_ZSTD if self.version == VERSION_ZSTD => {
                    let Some((h, after)) = take::<32>(&rest[1..]) else {
                        break;
                    };
                    let Some((len, after)) = take::<8>(after) else {
                        break;
                    };
                    let Some((n, after)) = take::<8>(after) else {
                        break;
                    };
                    let Some(n) = usize::try_from(u64::from_be_bytes(n))
                        .ok()
                        .filter(|&n| n <= after.len())
                    else {
                        break;
                    };
                    (
                        Entry::Zstd(Hash(h), u64::from_be_bytes(len), &after[..n]),
                        ZSTD_OVERHEAD + n,
                    )
                }
                t => return Err(bad(&format!("unknown record tag {t}"))),
            };
            if !self.seen.insert(*entry.hash()) {
                return Err(bad(&format!("{} answered twice", entry.hash())));
            }
            self.records += 1;
            on(entry)?;
            at += used;
        }
        self.buf.drain(..at);
        Ok(())
    }

    /// The answer has ended: anything short of the end record is a fault.
    pub fn finish(&self) -> Result<()> {
        match self.ended {
            true => Ok(()),
            false => Err(Error::Invalid(
                "blob batch answer: no end record".to_string(),
            )),
        }
    }
}

/// The blobs of a `POST /v1/blobs/upload` body (ADR 0134), in order. The
/// framing is [`decode`]'s, and every fault it refuses is refused here; a
/// `missing` record is refused too, and so is a body of more than
/// `max_records` records, found before the record past the limit is read.
/// Each length is checked against the bytes left before anything is sliced,
/// so a body never makes the reader allocate more than its own size.
pub fn decode_upload(bytes: &[u8], max_records: usize) -> Result<Vec<(Hash, &[u8])>> {
    let bad = |what: &str| Error::Invalid(format!("blob upload body: {what}"));
    let (&version, mut rest) = bytes.split_first().ok_or_else(|| bad("empty"))?;
    if version != VERSION {
        return Err(bad(&format!("unknown version {version}")));
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    loop {
        let (&tag, after) = rest.split_first().ok_or_else(|| bad("no end record"))?;
        rest = after;
        match tag {
            TAG_END => {
                let (count, after) = take::<4>(rest).ok_or_else(|| bad("cut end record"))?;
                if !after.is_empty() {
                    return Err(bad("bytes after the end record"));
                }
                if u32::from_be_bytes(count) as usize != out.len() {
                    return Err(bad("record count does not match"));
                }
                return Ok(out);
            }
            TAG_BLOB => {
                if out.len() >= max_records {
                    return Err(bad(&format!(
                        "more than {max_records} blobs; split the batch"
                    )));
                }
                let (h, after) = take::<32>(rest).ok_or_else(|| bad("cut blob record"))?;
                let (len, after) = take::<8>(after).ok_or_else(|| bad("cut blob record"))?;
                let len = usize::try_from(u64::from_be_bytes(len))
                    .ok()
                    .filter(|&n| n <= after.len())
                    .ok_or_else(|| bad("cut blob record"))?;
                let (data, after) = after.split_at(len);
                rest = after;
                let h = Hash(h);
                if !seen.insert(h) {
                    return Err(bad(&format!("{h} sent twice")));
                }
                out.push((h, data));
            }
            TAG_MISSING => return Err(bad("a missing record has no place in an upload")),
            t => return Err(bad(&format!("unknown record tag {t}"))),
        }
    }
}

/// `data` as one zstd frame at [`ZSTD_LEVEL`], or `None` when it should go
/// as it is: shorter than [`ZSTD_MIN_LEN`], or a frame that saves less than
/// a twentieth (already compressed data, mostly).
pub fn pack(data: &[u8]) -> Option<Vec<u8>> {
    Packer::new().ok()?.pack(data).ok()?.map(<[u8]>::to_vec)
}

/// [`pack`] for many blobs: one zstd context, and one scratch buffer of the
/// largest bound, so a frame kept afterwards can be copied out at its exact
/// size instead of keeping an allocation sized for the raw blob.
pub struct Packer {
    zstd: zstd::bulk::Compressor<'static>,
    scratch: Vec<u8>,
}

impl Packer {
    /// Fails when zstd cannot make its context (out of memory).
    pub fn new() -> Result<Self> {
        let zstd = zstd::bulk::Compressor::new(ZSTD_LEVEL)
            .map_err(|e| Error::Other(format!("zstd context: {e}")))?;
        Ok(Packer {
            zstd,
            scratch: Vec::new(),
        })
    }

    /// As [`pack`], but telling the two kinds of `None` apart: `Ok(None)`
    /// when the size or saving rule leaves the blob as it is, which holds
    /// for good, and an error when compression itself failed, which another
    /// try may get past. The frame lives in the scratch buffer until the
    /// next call.
    pub fn pack(&mut self, data: &[u8]) -> Result<Option<&[u8]>> {
        if data.len() < ZSTD_MIN_LEN {
            return Ok(None);
        }
        self.scratch.clear();
        self.scratch
            .reserve(zstd::zstd_safe::compress_bound(data.len()));
        let n = self
            .zstd
            .compress_to_buffer(data, &mut self.scratch)
            .map_err(|e| Error::Other(format!("zstd: {e}")))?;
        Ok((n < data.len() - data.len() / 20).then(|| &self.scratch[..n]))
    }
}

/// The blob in a zstd record: `frame` must be exactly one zstd frame that
/// needs a window of at most 2^[`ZSTD_WINDOW_LOG_MAX`] bytes and unpacks to
/// exactly `len` bytes. Memory grows with what the frame gives,
/// never with `len` alone, and stops one byte past `len`. Any fault is
/// [`Error::Invalid`]; the caller drops that blob and fetches it raw, as it
/// would a blob that does not hash to its hash.
pub fn unpack(frame: &[u8], len: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    let bad = |what: &str| Error::Invalid(format!("blob batch answer: zstd record: {what}"));
    match zstd::zstd_safe::find_frame_compressed_size(frame) {
        Ok(n) if n == frame.len() => {}
        Ok(_) => return Err(bad("bytes after the frame")),
        Err(_) => return Err(bad("not a whole zstd frame")),
    }
    let mut decoder = zstd::stream::read::Decoder::with_buffer(frame)
        .map_err(|e| bad(&e.to_string()))?
        .single_frame();
    decoder
        .window_log_max(ZSTD_WINDOW_LOG_MAX)
        .map_err(|e| bad(&e.to_string()))?;
    let mut out = Vec::new();
    decoder
        .take(len.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| bad(&format!("damaged frame: {e}")))?;
    match (out.len() as u64).cmp(&len) {
        std::cmp::Ordering::Equal => Ok(out),
        std::cmp::Ordering::Greater => Err(bad(&format!("unpacks past its length {len}"))),
        std::cmp::Ordering::Less => Err(bad(&format!("unpacks to {} bytes, not {len}", out.len()))),
    }
}

fn take<const N: usize>(b: &[u8]) -> Option<([u8; N], &[u8])> {
    let head = b.get(..N)?;
    Some((head.try_into().ok()?, &b[N..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record as a [`Decoder`] hands it on, owned: `None` for missing.
    type Owned = (Hash, Option<Vec<u8>>);

    /// What a [`Decoder`] hands on, owned.
    fn streamed(bytes: &[u8], piece: usize) -> (Vec<Owned>, Result<()>) {
        let mut d = Decoder::new();
        let mut got = Vec::new();
        for p in bytes.chunks(piece.max(1)) {
            let r = d.feed(p, &mut |e| {
                got.push(match e {
                    Entry::Blob(h, b) => (h, Some(b.to_vec())),
                    Entry::Missing(h) => (h, None),
                    Entry::Zstd(h, n, f) => (h, Some(unpack(f, n).unwrap())),
                });
                Ok(())
            });
            if r.is_err() {
                return (got, r);
            }
        }
        let r = d.finish();
        (got, r)
    }

    #[test]
    fn a_streamed_answer_gives_what_decode_gives_in_any_pieces() {
        let (a, b) = (Hash::of_blob(b"a"), Hash::of_blob(b""));
        let big = vec![7u8; 100_000];
        let c = Hash::of_blob(&big);
        let gone = Hash::of_blob(b"gone");
        let mut e = Encoder::new();
        e.blob(&a, b"a");
        e.missing(&gone);
        e.blob(&b, b"");
        e.blob(&c, &big);
        let bytes = e.finish();
        let whole: Vec<(Hash, Option<Vec<u8>>)> = decode(&bytes)
            .unwrap()
            .into_iter()
            .map(|e| match e {
                Entry::Blob(h, d) => (h, Some(d.to_vec())),
                Entry::Missing(h) => (h, None),
                Entry::Zstd(h, n, f) => (h, Some(unpack(f, n).unwrap())),
            })
            .collect();
        for piece in [1, 2, 7, 41, 4096, bytes.len()] {
            let (got, r) = streamed(&bytes, piece);
            r.unwrap();
            assert_eq!(got, whole, "pieces of {piece}");
        }
    }

    #[test]
    fn a_cut_answer_keeps_the_records_before_the_cut() {
        let (a, b) = (Hash::of_blob(b"a"), Hash::of_blob(b"bb"));
        let mut e = Encoder::new();
        e.blob(&a, b"a");
        e.blob(&b, b"bb");
        let bytes = e.finish();
        // Cut inside the second blob's bytes.
        let cut = 1 + BLOB_OVERHEAD + 1 + BLOB_OVERHEAD + 1;
        let (got, r) = streamed(&bytes[..cut], 3);
        assert_eq!(got, vec![(a, Some(b"a".to_vec()))]);
        assert!(r.unwrap_err().to_string().contains("no end record"));
    }

    #[test]
    fn a_streamed_answer_refuses_what_decode_refuses() {
        let a = Hash::of_blob(b"a");
        let mut e = Encoder::new();
        e.blob(&a, b"a");
        let good = e.finish();
        let mut after = good.clone();
        after.push(0);
        let mut twice = Encoder::new();
        twice.blob(&a, b"a");
        twice.blob(&a, b"a");
        let mut miscount = good.clone();
        let n = miscount.len();
        miscount[n - 1] = 9;
        let mut tag = vec![VERSION, 9];
        tag.extend_from_slice(&[0; 40]);
        for (bytes, what) in [
            (vec![3u8], "unknown version"),
            (after, "bytes after the end record"),
            (twice.finish(), "answered twice"),
            (miscount, "record count does not match"),
            (tag, "unknown record tag"),
        ] {
            for piece in [1, 5, bytes.len()] {
                let (_, r) = streamed(&bytes, piece);
                let e = r.unwrap_err().to_string();
                assert!(e.contains(what), "{what}, pieces of {piece}: {e}");
            }
        }
    }

    #[test]
    fn round_trip() {
        let (a, b) = (Hash::of_blob(b"a"), Hash::of_blob(b""));
        let gone = Hash::of_blob(b"gone");
        let mut e = Encoder::new();
        assert!(e.is_empty());
        e.blob(&a, b"a");
        e.missing(&gone);
        e.blob(&b, b"");
        let bytes = e.finish();
        assert_eq!(
            decode(&bytes).unwrap(),
            [
                Entry::Blob(a, b"a"),
                Entry::Missing(gone),
                Entry::Blob(b, b"")
            ]
        );
        assert_eq!(decode(&Encoder::new().finish()).unwrap(), []);
    }

    /// The layout is a wire format: these bytes must keep decoding.
    #[test]
    fn golden_bytes() {
        let h = Hash([7; 32]);
        let mut e = Encoder::new();
        e.blob(&h, b"hi");
        let mut want = vec![1, 1];
        want.extend([7; 32]);
        want.extend([0, 0, 0, 0, 0, 0, 0, 2]);
        want.extend(b"hi");
        want.extend([0, 0, 0, 0, 1]);
        assert_eq!(e.finish(), want);
    }

    #[test]
    fn uploads_decode_blobs_only() {
        let (a, b) = (Hash::of_blob(b"a"), Hash::of_blob(b""));
        let mut e = Encoder::new();
        e.blob(&a, b"a");
        e.blob(&b, b"");
        let bytes = e.finish();
        assert_eq!(
            decode_upload(&bytes, 2).unwrap(),
            [(a, &b"a"[..]), (b, &b""[..])]
        );
        assert!(decode_upload(&bytes, 1)
            .unwrap_err()
            .to_string()
            .contains("more than 1"));
        assert_eq!(decode_upload(&Encoder::new().finish(), 0).unwrap(), []);
        // Every cut and every trailing byte is refused.
        for n in 0..bytes.len() {
            assert!(decode_upload(&bytes[..n], 9).is_err(), "cut at {n}");
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(decode_upload(&trailing, 9).is_err());
        let mut missing = Encoder::new();
        missing.missing(&a);
        assert!(decode_upload(&missing.finish(), 9).is_err());
        let mut twice = Encoder::new();
        twice.blob(&a, b"a");
        twice.blob(&a, b"a");
        assert!(decode_upload(&twice.finish(), 9).is_err());
        // A length past the end, even one that overflows usize, is refused
        // before anything is sliced.
        let mut huge = vec![1, 1];
        huge.extend([0; 32]);
        huge.extend(u64::MAX.to_be_bytes());
        huge.extend([0; 16]);
        assert!(decode_upload(&huge, 9).is_err());
    }

    #[test]
    fn framing_faults_are_refused() {
        let h = Hash::of_blob(b"x");
        let mut e = Encoder::new();
        e.blob(&h, b"x");
        let good = e.finish();
        // Every cut is refused, never read as a shorter answer.
        for n in 0..good.len() {
            assert!(decode(&good[..n]).is_err(), "cut at {n}");
        }
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(decode(&trailing).is_err());
        let mut version = good.clone();
        version[0] = 3;
        assert!(decode(&version).is_err());
        let mut tag = good.clone();
        tag[1] = 9;
        assert!(decode(&tag).is_err());
        let mut count = good.clone();
        *count.last_mut().unwrap() = 2;
        assert!(decode(&count).is_err());
        let mut twice = Encoder::new();
        twice.blob(&h, b"x");
        twice.missing(&h);
        assert!(decode(&twice.finish()).is_err());
        // A length past the end, even one that overflows usize.
        let mut huge = vec![1, 1];
        huge.extend([0; 32]);
        huge.extend(u64::MAX.to_be_bytes());
        assert!(decode(&huge).is_err());
    }

    /// Bytes that do not compress: a hash chain.
    fn noise(n: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut h = Hash::of_blob(b"seed");
        while out.len() < n {
            out.extend_from_slice(h.as_bytes());
            h = Hash::of_blob(h.as_bytes());
        }
        out.truncate(n);
        out
    }

    fn text(n: usize) -> Vec<u8> {
        b"fn main() { println!(\"hello\"); }\n"
            .iter()
            .copied()
            .cycle()
            .take(n)
            .collect()
    }

    #[test]
    fn pack_leaves_tiny_empty_and_incompressible_blobs_raw() {
        assert_eq!(pack(b""), None);
        assert_eq!(pack(&text(ZSTD_MIN_LEN - 1)), None);
        assert_eq!(pack(&noise(100_000)), None);
        let t = text(10_000);
        let f = pack(&t).unwrap();
        assert!(f.len() < t.len() / 10);
        assert_eq!(unpack(&f, t.len() as u64).unwrap(), t);
    }

    /// One packer reused across blobs, large then small, gives each blob the
    /// frame a fresh one would.
    #[test]
    fn a_reused_packer_packs_each_blob_as_a_fresh_one() {
        let mut p = Packer::new().unwrap();
        for t in [text(200_000), text(500), noise(5_000), text(30_000)] {
            let f = p.pack(&t).unwrap().map(<[u8]>::to_vec);
            assert_eq!(f, pack(&t));
            if let Some(f) = f {
                assert_eq!(unpack(&f, t.len() as u64).unwrap(), t);
            }
        }
    }

    #[test]
    fn a_zstd_answer_round_trips_whole_and_in_pieces() {
        let t = text(50_000);
        let (a, b, c) = (Hash::of_blob(&t), Hash::of_blob(b"x"), Hash::of_blob(b""));
        let gone = Hash::of_blob(b"gone");
        let mut e = Encoder::with_zstd();
        e.zstd(&a, t.len() as u64, &pack(&t).unwrap());
        e.blob(&b, b"x");
        e.missing(&gone);
        e.blob(&c, b"");
        let bytes = e.finish();
        assert_eq!(bytes[0], VERSION_ZSTD);
        let whole = decode(&bytes).unwrap();
        assert!(matches!(whole[0], Entry::Zstd(h, n, _) if h == a && n == t.len() as u64));
        assert_eq!(
            &whole[1..],
            [
                Entry::Blob(b, b"x"),
                Entry::Missing(gone),
                Entry::Blob(c, b"")
            ]
        );
        for piece in [1, 3, 49, 4096, bytes.len()] {
            let (got, r) = streamed(&bytes, piece);
            r.unwrap();
            assert_eq!(
                got,
                vec![
                    (a, Some(t.clone())),
                    (b, Some(b"x".to_vec())),
                    (gone, None),
                    (c, Some(Vec::new()))
                ],
                "pieces of {piece}"
            );
        }
        // Cut in the middle of the frame: nothing whole is lost, the cut
        // record is not handed on, and the answer is not taken as whole.
        let mut first = Encoder::with_zstd();
        first.blob(&b, b"x");
        first.zstd(&a, t.len() as u64, &pack(&t).unwrap());
        let bytes = first.finish();
        let cut = 1 + BLOB_OVERHEAD + 1 + ZSTD_OVERHEAD + 5;
        for piece in [1, 7, cut] {
            let (got, r) = streamed(&bytes[..cut], piece);
            assert_eq!(got, vec![(b, Some(b"x".to_vec()))]);
            assert!(r.unwrap_err().to_string().contains("no end record"));
        }
        for n in 0..bytes.len() {
            assert!(decode(&bytes[..n]).is_err(), "cut at {n}");
        }
    }

    #[test]
    fn a_zstd_record_belongs_to_version_2_answers_only() {
        let mut v2 = Encoder::with_zstd();
        v2.zstd(&Hash([1; 32]), 3, b"abc");
        let mut v1 = v2.finish();
        v1[0] = VERSION;
        let e = decode(&v1).unwrap_err().to_string();
        assert!(e.contains("unknown record tag 3"), "{e}");
        let (_, r) = streamed(&v1, 1);
        assert!(r.unwrap_err().to_string().contains("unknown record tag 3"));
        // Uploads stay version 1, whatever they hold.
        let mut up = Encoder::with_zstd();
        up.blob(&Hash::of_blob(b"a"), b"a");
        let e = decode_upload(&up.finish(), 9).unwrap_err().to_string();
        assert!(e.contains("unknown version 2"), "{e}");
    }

    #[test]
    fn unpack_refuses_any_frame_that_is_not_exactly_the_blob() {
        let t = text(10_000);
        let f = pack(&t).unwrap();
        let n = t.len() as u64;
        let refuse = |frame: &[u8], len: u64, what: &str| {
            let e = unpack(frame, len).unwrap_err().to_string();
            assert!(e.contains(what), "{what}: {e}");
        };
        // Longer than it says: stops one byte past, never unpacks it all.
        refuse(&f, 10, "past its length 10");
        refuse(&f, n - 1, "past its length");
        refuse(&f, n + 1, "not 10001");
        let mut trailing = f.clone();
        trailing.push(0);
        refuse(&trailing, n, "bytes after the frame");
        let mut two = f.clone();
        two.extend_from_slice(&f);
        refuse(&two, 2 * n, "bytes after the frame");
        refuse(&f[..f.len() - 1], n, "not a whole zstd frame");
        refuse(b"", 0, "not a whole zstd frame");
        refuse(&noise(64), 64, "not a whole zstd frame");
        // A frame damaged inside: framing intact, contents wrong.
        let mut damaged = f.clone();
        let mid = damaged.len() / 2;
        damaged[mid] ^= 0xff;
        let r = unpack(&damaged, n);
        assert!(r.is_err() || r.unwrap() != t);
        // A huge declared length allocates only what the frame gives.
        assert!(unpack(&f, u64::MAX).is_err());
    }

    /// Version 2 framing is a wire format too.
    #[test]
    fn golden_bytes_of_version_2() {
        let h = Hash([7; 32]);
        let mut e = Encoder::with_zstd();
        e.zstd(&h, 5, b"FRAME");
        e.blob(&h, b"");
        let mut want = vec![2, 3];
        want.extend([7; 32]);
        want.extend([0, 0, 0, 0, 0, 0, 0, 5]);
        want.extend([0, 0, 0, 0, 0, 0, 0, 5]);
        want.extend(b"FRAME");
        want.extend([1]);
        want.extend([7; 32]);
        want.extend([0; 8]);
        want.extend([0, 0, 0, 0, 2]);
        assert_eq!(e.finish(), want);
    }

    /// A frame that asks for a window above 8 MiB is refused before the
    /// decoder allocates it; a blob above 8 MiB packed by [`pack`] needs no
    /// such window and comes back.
    #[test]
    fn unpack_bounds_the_window() {
        use std::io::Write;
        let big = text(9 << 20);
        let f = pack(&big).unwrap();
        assert_eq!(unpack(&f, big.len() as u64).unwrap(), big);
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        enc.window_log(ZSTD_WINDOW_LOG_MAX + 1).unwrap();
        enc.write_all(&big).unwrap();
        let wide = enc.finish().unwrap();
        // A decoder without the bound reads it.
        assert_eq!(zstd::stream::decode_all(&wide[..]).unwrap(), big);
        let e = unpack(&wide, big.len() as u64).unwrap_err().to_string();
        assert!(e.contains("too much memory"), "{e}");
    }
}

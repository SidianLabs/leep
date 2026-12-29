# 0148. Compressed blob batches
Status: Proposed (step 1 built; stored frames rejected; a cache of frames built)
Date: 2026-12-26

## Context
A cold `leep clone` or checkout gets its file contents from
`POST /v1/blobs/batch` (ADR 0111), and the answer carries every blob raw.
ADR 0111 left compression out: "revisit with `Accept-Encoding: zstd` if
bandwidth, not latency, becomes the bound". Agents clone into fresh
sandboxes all the time, often over links far slower than the server's disk,
so we measured.

Two trees, a release build, a local scratch server (SQLite, file blobs)
behind a counting proxy, and a fresh cache for each clone:

- A, the Leep tree: 1,536 files, 22.2 MB.
- B, a cargo registry source tree of public crates: 25,617 files, 507 MB
  after dedup, four of them over 8 MiB.

The bytes of a clone today (response bodies):

| | listing (`GET /v1/files`) | `POST /v1/blobs/batch` | per-blob `GET` | total |
|---|---|---|---|---|
| A | 0.24 MB, 1 page | 22.23 MB, 6 answers | none | 22.5 MB |
| B | 5.35 MB, 3 pages | 507.3 MB, 77 answers | none | 512.6 MB |

Locally, B clones in 4.3 s with 5.2 s of client CPU and 2.6 to 2.9 s of
server CPU. The client is CPU bound (hashing and writing), so 4.3 s is its
floor at any line speed.

zstd on the same blobs, measured offline with the zstd crate the
workspace uses (single thread; blobs that do not shrink counted raw):

| | each blob its own frame, L1 / L3 / L9 | each answer one stream, L1 / L3 / L9 |
|---|---|---|
| A, 22.2 MB | 7.2 / 6.8 / 6.3 MB | 6.6 / 5.8 / 4.9 MB |
| B, 506 MB | 90.1 / 85.1 / 75.9 MB | 76.5 / 65.0 / 53.6 MB |

Compressing B costs 1.8 s of server CPU at L1 for each blob as its own
frame, and 1.1, 1.4 and 6.7 s at L1, L3 and L9 for each answer as one
stream. Decompressing costs the client 0.3 to 0.9 s.

Clone time of B at line speed with a 40 ms round trip. These are
**calculated, not measured** (no traffic shaping was available): bytes × 8
/ rate, plus one round trip for each of connect, TLS and the ref, each
listing page, and each round of 4 batches in flight. TCP slow start and
window limits are left out.

| B | 1000 Mbit/s | 100 Mbit/s | 20 Mbit/s |
|---|---|---|---|
| today, 512.6 MB | 5.1 s | 42 s | 206 s |
| each blob L1, 92 MB | 1.8 s (floor 4.3 s) | 8.4 s | 38 s |
| each answer L3, 66 MB | 1.6 s (floor 4.3 s) | 6.3 s | 28 s |

For A, the same rows give 0.4 / 2.0 / 9.2 s and 0.3 / 0.8 / 3.2 s.
These are the estimates the design was made on; the measured figures
follow the decision. Source code shrinks 3 to 6 times. Slow links gain
about 5 times, and a fast LAN gains nearly nothing.

## Decision

### 1. Negotiated by a request field, not by HTTP content coding
`BlobBatchRequest` gains `encodings: Vec<String>`, with `#[serde(default)]`
and left out when empty. A client names `zstd` only to a server whose
features (`GET /v1/ready`, or the `Leep-Features` header, ADR 0120) list
`blob-batch-zstd`. The server ignores names it does not know.

We do not use `Accept-Encoding` and `Content-Encoding`. The public server
sits behind a proxy that may rewrite `Accept-Encoding` on the way in, and
decode or re-encode a coded answer on the way out. A body format of our own
is opaque to it, and works the same with or without the proxy.

### 2. Version 2 of the answer framing
A server that uses `zstd` answers in version 2: version byte `0x02`, and
the records of version 1 with the same meaning (`0x00` end, `0x01` blob,
`0x02` missing), plus one more:

- `0x03` zstd: the 32-byte hash, the blob's length as a big-endian `u64`,
  the frame's length as a big-endian `u64`, then exactly one zstd frame.

Each blob is its own frame, at level 1. A blob goes raw (`0x01`) when it is
shorter than 128 bytes, or when its frame would save less than a twentieth
(mostly already compressed data). A version 1 answer never holds a `0x03`
record. Uploads (`POST /v1/blobs/upload`, ADR 0134) stay version 1 only;
`decode_upload` refuses version 2.

### 3. The server
The server reads blobs exactly as before (`Repo::read_contents`, with every
check a read makes today). The byte budget still counts raw bytes, so a
request holds no more than before. Each read of up to 32 blobs is
compressed on the blocking pool, under one permit of a semaphore shared by
all requests (half the cores). A read that finds no permit free goes raw:
a busy server spends bytes, never a wait or a 503.

### 4. The client
The decoder hands a `0x03` record on as it does a blob, and `blob_batch::unpack`
checks it. The frame must be exactly one zstd frame with nothing after it,
needing a window of at most 8 MiB (window log 23): the decoder's default
would let a small frame make the client allocate 128 MiB, once per batch
in flight. `pack` at level 1 uses a far smaller window, whatever the size
of the blob.
It must unpack to exactly the stated length. Memory grows with what the
frame yields, never with the stated length alone, and unpacking stops one
byte past it. The client also refuses, without unpacking, a record that
states more than the size the blob was listed with (or than a batch, for a
size it does not know). Then the blob is hashed as before (`Cache::put`). A
bad frame inside sound framing drops only that blob, which the per-blob
`GET /v1/blobs/{hash}` then fetches raw, as with a blob that does not hash
to its hash. That GET is unchanged and always raw.

Every command that fills the cache through `Cache::prefetch` gains: clone,
checkout, switch, sync, `workspace add`, `reset --hard`.

### 5. Compatibility
An old client sends no `encodings` and gets version 1, byte for byte as
before. A new client never names `zstd` to an old server, and an old
server would ignore the field anyway and answer version 1, which the client
reads. No stored object, hash or existing field changes. Version 1's
golden bytes are unchanged, and version 2 has its own.

## Measured after step 1
The same two trees, with release builds, on a local scratch server over
loopback, with a fresh cache for each clone. Before is main as it was; after
is step 1.

Bytes of a clone (response bodies, counted at a proxy). There were no
per-blob `GET`s in any clone:

| | before | after | batches before → after |
|---|---|---|---|
| A | 22.50 MB | 7.55 MB (3.0×) | 22.26 → 7.31 MB, 6 answers |
| B | 512.66 MB | 96.61 MB (5.3×) | 507.31 → 91.26 MB, 76 answers |

An old client against the new server, and a new client against the old
server, sent exactly the bytes of before, and both cloned.

Clone time and CPU on loopback, with no bandwidth limit (3 runs each; CPU
is user plus system):

| | wall | client CPU | server CPU |
|---|---|---|---|
| A before | 0.19–0.22 s | 0.25 s | 0.03–0.15 s |
| A after | 0.26–0.30 s | 0.32 s | 0.17–0.31 s |
| B before | 3.82–3.95 s | 4.7 s | 2.0–2.2 s |
| B after | 4.76–5.01 s | 5.8 s | 3.9–4.3 s |

Compression sits on the critical path, so with no bandwidth limit a clone
of B takes about 1 s longer, and each clone costs the server about twice
the CPU. With the measured bytes, the calculated times of B at 1000, 100
and 20 Mbit/s with a 40 ms round trip are 5.1, 42 and 206 s before, and
1.8, 8.7 and 40 s after. At 1000 Mbit/s the local floor decides after
the change (4.9 s), while before it the line still decides (512.66 MB take
about 5.1 s), so there is no real difference; the loss of about 1 s shows
only on links faster than that.

Eight at once, on a machine of 8 cores (4 compression permits). Eight
clients asked for all of B at the same moment, as the CLI does (lists of
1024 hashes, 4 in flight, asking again for what was left out). This was a
replay without a checkout, because 8 working copies and caches of B do not
fit the test machine's disk.

| B, 8 clients | wall for all | bytes each | server CPU |
|---|---|---|---|
| before | 4.00 s | 507.3 MB | 6.1 s |
| after | 2.57 s | 329.3 MB | 12.0 s |

About 57% of the answers went raw, because their reads found no permit
free. Nothing waited, and nothing was refused. Eight real clones of A at
once took 0.47 s before and 0.51 s after, with 0.56 and 1.02 s of server
CPU.

## Step 2, rejected: sending stored frames as they are
Land and upload packs store each blob as one whole zstd frame at level 1
(`packput.rs`). That frame could go out as a `0x03` record without being
decoded or compressed again. Deltas (`repack`) need their base, so they
would still be decoded and compressed again.

It would need a new `BlobStore` method returning a whole stored frame,
with a default of "none" and answers from the filesystem and object
stores. It would skip the server's own check that a stored object decodes
to its hash (`finish` in `leep-store/src/packset.rs`). Damage would then
first show on a client: the client drops the record and asks
`GET /v1/blobs/{hash}`, which decodes and answers the server's own
`corrupt packed object` error as a 500. Nothing scrubs the store
periodically; only `leep-server verify --rehash` decodes reachable blobs.

We measured how much of a store it could serve, on a scratch store. The
store held the Leep tree plus a 13 MB and a 12 MB file, then 40 lands that
each changed 25 files:

| Head blobs (1,543) | whole frames | deltas | loose |
|---|---|---|---|
| after the lands | 1,541 (L1) | 0 | 2 (the large files, raw) |
| after the incremental repack the auto repack runs (ADR 0100, L9) | 708 (46%) | 835 (54%) | 0 |
| after `repack --full`, at L9 or L22 | the same: frames are reused | | |

By source bytes, leaving out the two large files, a third of the head is
whole frames after the auto repack. The changed files' head versions are
deltas against their previous versions, so they cannot be sent without
their bases. A first `repack --full --level 22` writes large blobs as
single-segment frames of their own size (12 and 13 MB windows), over the
8 MiB limit of section 4, so those would be decoded too. A live store is
all whole frames only between a land and the next auto repack.

So stored frames would save CPU on about a third of the bytes, at the
price of a new read path and a skipped check. We rejected them, and built
the cache below instead.

## Step 2b: a cache of frames
The server keeps what blobs pack to in memory, by blob hash
(`--batch-frame-cache-bytes`, default 128 MiB, `0` turns it off). A hash
names its bytes forever, so an entry is never stale. An entry holds the
frame, or a mark that the blob stays raw, so an incompressible blob is not
tried again. Only the size and saving rules leave that mark: a blob whose
compression failed (no zstd context, a failed call) is sent raw and gets
no entry, so a later clone tries it again. Blobs under the 128-byte minimum get no entry.

- The cache is asked only after `read_contents` has answered the blob, so
  every check of a read still runs. A blob that is gone, or that may not be
  read, is never answered from the cache.
- A hit needs no compression permit. Only misses are compressed, under a
  permit as in step 1, and kept. A miss is compressed by whoever asks:
  clones that start together on a cold cache may each compress the same
  blobs. Clones after the first take them from the cache. We did not add a
  wait for work in flight.
- An entry is charged its frame plus 160 bytes for its key and slots, so
  many stays-raw entries are bounded too. A frame over an eighth of the
  cache is not kept. (Since changed: that undercounted by about 15%, so
  the cache now counts each frame as malloc allocates it, the map's whole
  table, which removals do not shrink, and the order's nodes.)
- Least recently used entries go first, but an entry used in the last 5
  minutes is never pushed out. A new entry that finds no room is not kept.
  With a plain LRU, a tree that packs to more than the cache is read in the
  same order by every clone, and each clone pushes out what the next one
  reads first: no hits at all. With the 5-minute rule the cache keeps the
  part it holds. Its limit: while one tree that fills the cache is cloned
  at least every 5 minutes, another tree gets no room. The misses counter
  shows it, and a larger cache is the answer.
- Frames are handed out as `Bytes`. The lock is never held while a frame
  is made or copied.

Measured with B, a release build on loopback, with the background repack
off so that CPU is the clones'. Each configuration ran in a fresh server
process. The cache of B holds 21,963 entries in 86.0 MB:

| B | server CPU, clone 1 | clones 2 and 3 | hits per clone after the first | 8 clients at once (warm): wall, bytes each, server CPU |
|---|---|---|---|---|
| cache off | 3.7 s | 3.6–3.7 s | — | 2.60 s, 325 MB, 12.1 s |
| 128 MiB (default) | (a) | 1.8–1.9 s | all | 1.46 s, 84 MB, 6.8 s |
| 44 MiB, plain LRU | 3.8 s | 3.7 s | 0 | 2.47 s, 262 MB, 12.1 s |
| 44 MiB, keep rule | 3.6 s | 2.6–2.7 s | 11,213 of 21,963 (51%) | 1.89 s, 235 MB, 8.8 s |

(a) The first clone of the first run also paid for the server's warmer
deriving the new ref's indexes (8.4 s); the 44 MiB runs show what a first
clone costs.

Clone wall time was 3.9 to 4.2 s with a warm cache, against 4.4 s with it
off.

What a full cache costs in resident memory, measured in a fresh server for
each case (glibc malloc, with the server's trim at its 64 MiB default), with
86.0 MB in the cache:

| B | cache on, 86.0 MB held | cache off | difference |
|---|---|---|---|
| 15 s after a warm clone, frames copied at their size | 467–471 MB | 386 MB (b) | about 85 MB |
| the same, frames shrunk in place (the first version) | 484–504 MB | 389–399 MB | 95–105 MB |
| idle 1 to 3 minutes after the 8 clients | 490–517 MB | 396–437 MB | 60–117 MB |

(b) A second run gave 414 MB, but that server was the first after the load
and also derived the new ref's indexes.

Straight after the 8 clients the server is at 0.7 to 0.85 GB with the cache
off and 0.9 to 1.15 GB with it on: that is the answers in flight, and it is
gone within a minute. A first measurement taken at that moment (1,008
against 747 MB) compared that, not the cache. The cache costs up to about
1.35 times what it holds. The measured server held 86.0 MB, under the
128 MiB default; the 170 MB of a full default cache is worked out from that
ratio, not measured. Each packing task compresses into one scratch buffer
with one zstd context, and copies the frame out at its exact size, so no
kept frame sits in an allocation sized for the raw blob.
## Not chosen
- **One zstd stream for each answer.** It is 15 to 30% smaller than a frame
  per blob (B at L3: 65 against 90 MB). But it cannot reuse stored frames
  (the stored frames of step 2), it ties the client's decode of a blob to every blob before it,
  and it costs more server CPU at the levels where it gains. A later version
  byte can add it if the numbers ask for it.
- **Levels above 1 on the fly.** L3 saves another 5% for each blob as its
  own frame, at about 1.1 times the CPU. L9 saves 16% at 4 times the CPU.
- **Compressing `GET /v1/blobs/{hash}`.** No clone above used it. It is the
  fallback after a bad record, and it streams to disk, so it stays raw.
- **Compressing the JSON file listing.** It is 1% of the bytes today and
  about 6% after this change. That is a separate, later change.
- **Ranges and resume of large blobs.** There are none today, raw or
  compressed, and this change adds none.

## Consequences
- A clone of a source tree sends 3 to 5 times fewer bytes (measured: 3.0
  and 5.3 times).
- Each clone costs the server about twice the CPU. With no bandwidth limit,
  a clone of B takes about 1 s longer (3.9 s against 4.9 s).
- A server spends up to half its cores compressing batch answers, and sends
  raw records when they are busy. Under 8 clients at once and no frame
  cache, more than half the answers went raw.
- With the frame cache, a tree is compressed once per server process while
  it fits (clones that start at the same moment may each compress it): later clones cost about the server CPU of before step 1, and 8
  clients at once all get packed answers. It holds up to
  `--batch-frame-cache-bytes` (128 MiB) in the cache, and about 1.35 times
  that resident when full (about 170 MB).
- Uploads are still raw. Compressing them, and storing the client's frames
  as they are, would need its own ADR.

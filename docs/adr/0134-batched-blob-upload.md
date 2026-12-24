# 0134. Batched blob upload
Status: Accepted
Date: 2026-12-23

## Context
A commit uploads every blob the server lacks with one
`PUT /v1/blobs/{hash}`, `LEEP_UPLOAD_JOBS` (32) at a time. Blobs are
small, so a commit of many new files is bound by requests, not bytes:
importing a 100,000-file tree (755 MB) made about 99,000 PUTs and took
62.5 s on localhost and 196 s at 50 ms round trip ("Full checkout at
100,000 files" in `docs/PERFORMANCE.md`). Every one of those requests
pays auth, routing, a body budget charge, a store write with its own
fsync share, a claim row and a condemnation read. ADR 0111 gave downloads
a batched path; uploads had none.

## Decision

### 1. `POST /v1/blobs/upload`
The body is declared `application/octet-stream`, like a single upload's
(another type is 415 before the body is read), in ADR 0111's framing
(`leep_core::blob_batch`, version 1) with blob records only: a version
byte, then per blob `0x01`, the 32-byte hash, a big-endian `u64` length
and the bytes, then the end record `0x00` and the record count as a
big-endian `u32`. `blob_batch::decode_upload` reads it and refuses, as
400 `invalid`, any framing fault `decode` refuses (another version, an
unknown tag, a cut record, a wrong count, trailing bytes, a hash twice),
a `missing` record, and more than `MAX_BLOB_UPLOAD_BATCH` (1024) records,
found before the record past the cap is read. A body with no records is
valid and stores nothing.

The answer is JSON, `BlobUploadResponse { stored }`, the number of blobs
in the batch, all of which are now stored. `GET /v1/ready` and the ADR
0120 feature header list `blob-upload-batch`.

It is a write: a `read` token gets 403 (`auth::needs_write`), and a
private checkout refuses it before it connects (`private::request_writes`).

### 2. All or nothing, then exactly a PUT's guarantees
`Repo::put_blob_batch` hashes every blob (off the async workers) and
checks every blob against object preimages (ADR 0041) before the first
write. One bad blob refuses the whole batch with 400 and stores nothing.
Then the batch goes through `put_rescuing_many` and one batch of
`blob-claim-v1` rows, the path `put_blobs` already used for imports
(ADR 0123). Each blob is written before its condemnation is read, a
condemned one is rescued through the same handshake with `gc collect`,
and its claim is written after its write, so GC treats a blob that came
in a batch exactly as one that came alone (ADR 0008, 0012). A store may
write the batch as one pack (ADR 0068); GC condemns, collects and
rescues objects in packs as it does loose ones.

### 3. Body limits
The route has its own body class, `blob-batch`. Its cap is
`MAX_BLOB_UPLOAD_BATCH_BYTES` (8 MiB) or `--max-blob-bytes` if that is
smaller, so a server that caps single blobs lower caps batches no
higher; there is no new flag. A larger declared length is 413 before the
body is read. A body without a declared length is charged the whole cap
against `--max-inflight-bytes` while it streams, as a blob upload is,
and is cut off with 413 at the cap.

A charge is given back when the request is dropped, whatever ends it:
an answer, an error, a cut body (400, nothing stored), a body idle past
`--body-idle-timeout`, a request past `--request-timeout`, or the client
going away, which drops the request's future. So a cancelled upload
always gives its budget back. If it is cancelled before `put_blob_batch`
starts writing, nothing is stored. The claims are written in one batch
after every blob is written, so a batch cancelled while writing, or one
the store fails part way, may leave blobs stored and *not* claimed. That
is safe: the client got no success, so it sends the batch again, which
stores what is missing (storing a blob twice is a no-op) and claims every
blob; until then, an unclaimed blob that GC condemns is simply missing,
and the next upload sends it again
(`gc::tests::a_batch_failed_part_way_is_claimed_when_sent_again`). A
batch cancelled after its claims are written leaves its blobs stored and
claimed without an answer: unreferenced uploads, which GC reclaims after
its grace window, as for a PUT whose answer was lost.

### 4. The client
Every command that uploads new files (`commit`, `amend`, `stash` and the
others that go through `snapshot::upload_changes`) batches when at least
two blobs are missing,
`LEEP_BLOB_UPLOAD_BATCH` is not `0`, and the server lists
`blob-upload-batch`. The feature list comes from the ADR 0120 header on
the `POST /v1/blobs/missing` answer, so this usually costs no request;
only if that header did not arrive is `GET /v1/ready` asked. A one-file
commit sends exactly what it did before: one PUT.

Blobs up to 1 MiB go in batches of at most 1024 blobs and 8 MiB framed,
four batches in flight; larger blobs, and everything for an older server,
go as single PUTs. Each attempt at a batch has a timeout of 30 s plus its
size at 32 KiB/s, at most 300 s (the per-blob download rule; a resend
after a dropped connection or a 503 gets a new one): a full batch has
286 s, so four full batches in flight time out on an uplink under about
4 x 8 MiB / 286 s, 115 KiB/s (under 1 Mbit/s), where single PUTs of small
files finished. A batch that times out therefore does not end the
command: the upload goes a step down and sends that batch again (safe,
since storing a blob twice is a no-op). The steps are four batches in
flight, then one, then one of at most 1 MiB, then a PUT per blob for the
rest, which finishes wherever single uploads did; a step that would send
the same batch the same way is skipped, and only a batch sent at the
current step moves it, so a burst of timeouts on one link is one step.
Once a batch fails for good, the other workers stop at their next
request instead of finishing their batches or single PUTs first.
The client says so once per step ("a batch of blobs timed out (a slow
link?); sending one batch at a time"). Each step down costs the timeout
of the batch that failed, up to 286 s at the first.

A `429` narrows how many batches are in flight, as for PUTs; a dropped
connection or a 503 with `Retry-After` resends the batch. An answer whose
`stored` is not the number of blobs sent fails the command, as does any
other failure, 5xx included, as a failed PUT does.

A 413, with or without a Leep error code (a server's own body limit
answers 413 too), or a 404, 405 or 411 that carries no Leep error code
(so a proxy or something else in between wrote it, not a Leep server),
means the path or the size is refused on the way. The client says so once
("refused a batch of blobs (HTTP N); sending the rest one at a time"),
does not send that batch again, and sends its blobs and every later
batch's as single PUTs.

### 5. The blob cache keeps copies
The blobs of a batch reach the store as slices of the request body. The
server's blob cache (`--cache-bytes`) charges an entry its length, so a
cached slice would keep its whole body, up to 8 MiB, alive for a few
bytes of charge: memory far past the setting, by up to the batch size
over the smallest blob. The cache therefore stores only bytes that own no
more than they hold (`cache::Owned`): what comes from outside (`put`,
`put_many`, and what the store answers a read with) is copied; only the
pack reader's decoded objects, vectors of their own, go in without a
copy. The copy is of what is cached, at most the capacity per entry.

### 6. Not chosen
- *A new server flag for the batch cap.* `--max-blob-bytes` already
  says how large a body an operator accepts for blobs; a second flag
  could only be set inconsistently with it.
- *Refusing a batch without a declared length with 411.* A blob PUT
  without one is accepted and charged the cap; a batch is treated the
  same, so the client needs no special case for a proxy that rechunks.
- *Retrying a refused batch smaller.* A 413 from a proxy states no limit;
  halving until it fits costs round trips on every commit, while single
  PUTs are the path that already works through that proxy.
- *Probing by POSTing.* As in ADR 0111, a status cannot tell an old
  server from a proxy; the feature list can.
- *Failing the command on a batch timeout.* It made batches worse than
  single PUTs on slow links, which they are meant to beat everywhere.
- *Letting the caller say whether bytes are a slice.* `Bytes` cannot
  tell, and a flag every caller must set right is a fault waiting for the
  next caller; a type the cache alone builds cannot be got wrong.

## Consequences
- Measured with release builds on one machine (`scripts/scale-checkout.sh`
  tree, 100,000 files, 755 MB; `docs/PERFORMANCE.md`, "Batched upload"):
  the first commit of the tree goes from 98,980 requests and 62.5 s to
  113 requests and about 25 s on localhost, and from 196 s to about
  24 s at 50 ms; the section has the server's memory and a 2,000-file
  comparison.
- One request may now write up to 1024 blobs. Rate limits count
  requests, so a batch costs a token one request; the 8 MiB cap and the
  in-flight budget bound what that request can make the server hold.
- Additive only: no stored format, no existing endpoint or field changed.
  Older clients never call it; new clients ask only servers listing the
  feature. The framing is ADR 0111's, fixed by
  `blob_batch::tests::golden_bytes`.
- The `blob_upload` fuzz target checks the decoder; the router fuzz target
  drives the route.

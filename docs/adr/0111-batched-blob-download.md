# 0111. Batched blob download
Status: Accepted
Date: 2026-12-12

## Context
A checkout fetches every blob it does not have cached with one
`GET /v1/blobs/{hash}`. Blobs are small (the Leep tree: 868 files, about
14 MB), so a cold checkout is bound by round trips, not bandwidth. Measured
from a cloud sandbox against `leep.sidian.dev` (review ref
`review/docs-checkout-benchmark`), one GET costs about 0.28 s: 869 files take
245 s one at a time, 18 s with 16 in flight and 9.8 s with 32. Parallel GETs
help, but each still pays a request's fixed costs (auth, routing, a store
read, a response) and many clients doing it at once multiply the server's
request rate. Agents in fresh sandboxes check out cold all the time.

`POST /v1/blobs/missing` already asks about many hashes in one request; the
download side had no equivalent.

## Decision

### 1. `POST /v1/blobs/batch`
The body is JSON, `BlobBatchRequest { hashes, max_bytes? }`: at most
`MAX_BLOB_BATCH` (1024) hashes, 400 otherwise. The answer is one
`application/octet-stream` body (`leep_core::blob_batch`):

- a version byte, `0x01`;
- per hash, in the order asked and each at most once (a repeat is answered
  once): `0x01`, the 32-byte hash, a big-endian `u64` length and the bytes;
  or `0x02` and the hash, for a blob the server does not have;
- an end record: `0x00` and the number of records before it as a big-endian
  `u32`. Nothing follows it.

The server reads blobs `GET_IN_FLIGHT` (32) at a time with `read_contents`
(`get_many`, misses asked again exactly, as a single GET does, ADR 0070) and
stops before the blob that would take the blob bytes past the budget:
`max_bytes` if the client sent a smaller one, else `MAX_BLOB_BATCH_BYTES`
(8 MiB). The first blob always comes, however large, so a client that asks
again for what was left out always progresses. A hash left out of the
answer was not reached: it is neither missing nor refused. Per request the
server holds at most the budget plus one read's worth of blobs, the same
order as 32 parallel single GETs.

It is a query: a `read` token may call it (`auth::needs_write`), like
`POST /v1/blobs/missing` and `POST /v1/context`. `GET /v1/ready` lists the
feature `blob-batch`.

### 2. The client verifies everything and trusts nothing it would not
`leep checkout` (and every command that materializes: `init`, `switch`,
`sync`, `reset --hard`, ...) calls `Cache::prefetch` with the blobs it is
about to write, before the existing per-blob fetch loop. Prefetch:

- skips blobs already in the cache, and does nothing for fewer than two;
- asks `GET /v1/ready` and does nothing unless `blob-batch` is listed, so an
  older server costs one request and never sees the new path (its router
  would answer 405 or a bare 404, and a proxy answers a bare 404 too);
- splits the list over up to 4 requests in flight, each asking again for
  what its answer left out until all came or an answer brought nothing new;
- keeps a blob only if the decoder accepted the whole answer (any framing
  fault rejects it all), the client asked for that hash, and the bytes hash
  to it (`Cache::put`).

Anything prefetch did not store is left to the per-blob loop, which fetches,
verifies and reports errors exactly as before. So a missing blob is still
a 404 naming it, and bad bytes are still `does not match` (exit 3). Prefetch
itself never fails a command. `LEEP_BLOB_BATCH=0` turns it off.

### 3. Not chosen
- *A tar or multipart body.* Both carry names, not hashes, and multipart
  needs boundary scanning; the framing above is 41 bytes per blob and
  decodes in one pass.
- *Streaming the answer.* The budget already bounds memory; a stream would
  let a cut connection look like a shorter answer. With the end record and
  count, a cut is always a decode error.
- *Compression.* Packs already store blobs compressed, and most proxies
  compress `application/octet-stream` poorly anyway; revisit with
  `Accept-Encoding: zstd` if bandwidth, not latency, becomes the bound.
- *Probing by POSTing and reading 404/405.* The proxy in front of the
  public server answers a bare 404 to a token-less request (note on
  `client.rs`), so a status cannot tell an old server from a proxy. The
  feature list can.

## Consequences
- A cold checkout of the Leep tree is four requests (14 MB split four
  ways, each under the 8 MiB budget) instead of 876. Measured with release
  builds, `leep-server` on SQLite and filesystem blobs behind a proxy that
  adds 0.14 s each way (0.28 s per request, the latency measured from a
  cloud sandbox), `leep init --ref main` of 876 files: 247.6 s one blob at a
  time (`LEEP_BLOB_BATCH=0`, today's serial loop), 1.48 to 1.59 s batched
  (three runs). The checked-out tree was byte-identical to the source. For
  comparison, 32 parallel GETs took 9.8 s against the public server. The
  remaining time is the listing, a few small requests and the writes; on a
  real link bandwidth will add to it (14 MB at 50 MB/s is about 0.3 s).
- One request may now read up to 1024 blobs. Rate limits count requests, so
  a batch costs a token one request; the byte budget and the 1024 cap bound
  what that request can make the server do.
- Additive only: no stored format, no existing endpoint or field changed.
  Old clients never call it; new clients detect old servers. The wire
  layout is fixed by `blob_batch::tests::golden_bytes`; a change to it is a
  new version byte, and a server answers only version 1 until a client can
  ask for another.
- The per-blob path stays, and stays the source of every error message.

*Amended 2026-12-23:* the features come from the `Leep-Features` header of
an answer the command already had (ADR 0120), and `GET /v1/ready` is asked
only when no answer named any feature: none carried the headers, or one
carried the version alone because something in between dropped the
features header. At most 64 blobs under 1 MiB in
all go in one request: there the round trip is the cost, and a split only
adds trips. Larger sets are split over 4 requests as above.

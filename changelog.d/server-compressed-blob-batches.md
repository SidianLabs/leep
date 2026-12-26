### Clones send compressed file contents
- **Added.** `POST /v1/blobs/batch` takes an optional `encodings` list. To a
  request that names `zstd`, a server that lists the `blob-batch-zstd`
  feature answers in version 2 of the batch framing, with each blob that
  shrinks as its own zstd frame (level 1, record `0x03`). Small and
  incompressible blobs still go raw, and so does every blob when the
  server's compression slots (half its cores) are busy (ADR 0148).
- **Changed.** Clone, checkout, switch, sync and `workspace add` ask for
  zstd records from a server with that feature. The client unpacks each
  record within its stated length and checks its hash as before. A record
  that does not unpack exactly is dropped, and its blob is fetched raw with
  `GET /v1/blobs/{hash}`. Older clients and older servers see no change.
  A clone of a source tree measured 3 to 5 times fewer bytes on the wire,
  for about twice the server CPU.

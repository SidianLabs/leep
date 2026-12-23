### Commits send new files in batches
- **Added.** `POST /v1/blobs/upload` takes up to 1024 blobs (8 MiB, or
  `--max-blob-bytes` if smaller) in one request, in the framing of the
  batched download, and stores them all or none; each is claimed and
  rescued from garbage collection exactly as a single upload is. Servers
  list the `blob-upload-batch` feature (ADR 0134).
- **Changed.** A commit of two or more new files sends files up to 1 MiB in
  batches to a server with that feature, four at a time; larger files, and
  every file for an older server, still go one `PUT` each. A one-file
  commit is unchanged. If a proxy refuses a batch (413, or a 404, 405 or
  411 not from Leep) the client says so once and sends the rest one at a
  time. `LEEP_BLOB_UPLOAD_BATCH=0` turns batching off.
- **Tests.** Router, body budget, auth and private-checkout tests, client
  fallback and slow-server tests, a `blob_upload` fuzz target, and GC
  claim and rescue tests for batches.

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
  time. A batch that times out (an uplink too slow for four at once) is
  sent again a step down, one at a time, then smaller, then one `PUT`
  per blob, instead of failing the commit. An answer that stored fewer
  blobs than were sent fails it, and once a batch fails for good the
  others stop at their next request. `LEEP_BLOB_UPLOAD_BATCH=0` turns
  batching off.
- **Changed.** The server's blob cache keeps copies of what it caches,
  so `--cache-bytes` bounds the memory it holds: a blob of a batch upload
  is a slice of the request body, and cached as it was it kept the whole
  body (up to 8 MiB) alive. Each entry is charged the allocation it keeps.
- **Tests.** Router, body budget, auth and private-checkout tests, client
  fallback, slow-server and slow-uplink tests, a test that a failed
  batch stops the others, a `blob_upload` fuzz
  target, GC claim and rescue tests for batches (one where the store
  fails part way), and cache tests that slices do not keep their buffers.

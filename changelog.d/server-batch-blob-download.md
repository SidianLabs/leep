### Cold checkouts fetch blobs in batches
- **Added.** `POST /v1/blobs/batch` answers up to 1024 blobs (8 MiB of
  content, or the first blob alone if larger) in one framed response, listed
  as the `blob-batch` ready feature; a read token may call it (ADR 0109).
- **Changed.** `leep checkout`, `init`, `switch` and the other commands that
  write files fetch missing blobs from such a server in a few batch requests
  instead of one request per file, verifying every blob against its hash;
  anything a batch leaves out, and every blob from an older server, is still
  fetched one by one. `LEEP_BLOB_BATCH=0` turns batching off. A cold
  checkout of the Leep tree (876 files) behind a 0.28 s round trip went
  from 248 s to 1.6 s.

### Fewer requests for a few small downloads
- **Changed.** A move that downloads at most 64 blobs under 1 MiB in all
  asks for them in one batch request instead of splitting them over up to
  four, and the server's features come from the headers of answers the
  command already had, so it no longer asks `GET /v1/ready` first (ADR
  0111, ADR 0120).
- **Fixed.** A `sync` with uncommitted changes that fails while saving them
  on the server now says that nothing changed locally.

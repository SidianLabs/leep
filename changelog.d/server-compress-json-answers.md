### Compressed JSON answers for listings and other large reads
- **Added.** The server compresses the JSON answers of the file listing,
  tree, log, diff, search, blame and the ref list with zstd or gzip (level 1)
  when the client offers it in `Accept-Encoding`, for answers of 8 KiB and
  more; `Vary: Accept-Encoding` is set on those routes. No other route,
  error or streamed answer is compressed, and requests are not
  ([ADR 0149](../docs/adr/0149-compressed-json-answers.md)).
- **Changed.** The CLI asks for zstd and gzip, and reads each JSON answer as
  it comes, refusing one past 1 GiB unpacked. Old clients and old servers
  work as before: without `Accept-Encoding` nothing is compressed.

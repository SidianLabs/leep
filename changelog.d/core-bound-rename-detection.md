### Rename detection has a bound on its work and runs beside the requests
- **Changed.** Rename detection compares line by line only the files that
  share a line, through an index from line to files; the others score 0
  (100 for two empty files) without it. Scores are as before. Pairing 1000 x
  1000 files of 30 lines that share none took 375 ms and takes 4 ms (release
  build, the same machine).
- **Changed.** Besides 1000 x 1000 candidate pairs and 256 MiB of candidates,
  similarity now also stops past 4 million distinct lines of candidates or
  200 million steps of its comparison (a line shared by a deleted and an
  added file); the diff then says `renames_truncated` and still lists exact
  renames, as for the other limits. The CLI counts the same, so it truncates
  the same diffs.
- **Changed.** On the server, all but small detections (`GET /v1/diff` with
  `renames=true`, `log --follow`, blame across renames, and the renames named
  in conflict reports) run on the blocking pool, each step under one of a
  quarter of the cores' permits, with at most 8 in progress at once. A
  detection stops reading once it is over a limit, and stops working when the
  request that asked for it goes away.

### Review ref notices say how many files are shared
- **Fixed.** The MCP tools showed only the first file of a `review_ref`
  notice (ADR 0140). They now say who last moved the other review ref and
  how many files it shares, with the ref's name and every named file in
  the fenced row. No request is added.
- **Added.** A `review_ref` notice carries in `count` how many files the
  two refs share, of which it names five. `leep status`, a land and the
  MCP tools say `7 files of yours, 5 named` when some went unnamed, and
  `at least 5` from a server that does not count them.

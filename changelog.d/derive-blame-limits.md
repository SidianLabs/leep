### Blame limits a version's size and says when it stopped short
- **Added.** `--blame-max-bytes` (default 64 MiB) and `--blame-max-lines`
  (default 1,048,576) bound the versions of a file a blame compares. A
  blame of a file past them is refused with 400 unless its blame is
  cached; a version past them further down the history is not compared,
  and its lines stay credited to the version made from it (ADR 0065).
- **Added.** `/v1/blame` answers carry `cut: {reason, at}` when the blame
  did not follow part of the history: `too_large`, or `walk_limit` past
  the walk bounds. `leep blame` prints a note on stderr and exits 0, and
  `leep_blame` in MCP adds a note line.
- **Docs.** ADR 0065 no longer says the `blame` read class is unbuilt.

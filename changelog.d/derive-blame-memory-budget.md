### Large blame replays share a memory budget
- **Added.** `--blame-memory` (`LEEP_BLAME_MEMORY`, default 1 GiB, `0`
  turns it off) bounds what large blame replays hold together. A replay
  estimated past 16 MiB reserves its estimate: a detached blame waits for
  room and gives its `blame` read permit back while it waits, while an
  inline blame or a line-log page is refused with the class's 503 and
  the blame warmer skips (ADR 0065, ADR 0074). A replay's diffs run in
  groups that fit what it was allowed, counted once the texts are read.
- **Added.** Metrics `leep_blame_memory_budget_bytes`,
  `leep_blame_memory_reserved_bytes` and `leep_blame_memory_waits_total`;
  budget refusals count in `leep_read_class_shed_total{class="blame"}`.

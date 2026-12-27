### The server shows a held worker
- **Added.** `leep-server` watches each worker of its async runtime with
  tokio's stable per-worker figures, from the stall watch's plain thread.
  A worker that stays unparked while its busy time does not move is held
  by one task; a hold of 1 s or more is one WARN line once it ends, with
  the worker and how long, counted in `leep_worker_holds_total`, and
  `leep_worker_held_seconds` is the longest hold in progress. A worker held
  among busy ones leaves the runtime's clock on time, so the stall lines
  do not show it. See "Stalls" in `docs/OPERATIONS.md`.

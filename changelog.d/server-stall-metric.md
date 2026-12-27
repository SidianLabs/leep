### The server shows when it stood still
- **Added.** `leep-server` times two clocks that tick every 100 ms, a task
  on the async runtime and a plain thread that allocates nothing and takes
  no lock: `leep_tick_lateness_seconds{clock}`. A stall of 1 s or more is
  one WARN line once it is over, counted in `leep_stalls_total{late}`. The
  line says whether only the runtime was late (its workers were blocked)
  or the whole process (it or the machine was stopped), with resident
  memory, malloc's figures and the last trim. `mallinfo2` is timed as
  `leep_malloc_info_seconds`. See "Stalls" in `docs/OPERATIONS.md`.

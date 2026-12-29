### A server on two CPUs no longer starts slow now and then
- **Fixed.** On Linux with glibc, the server's two async workers could take
  the same malloc arena as it started, and then waited on each other's
  allocations until it stopped: about one start in four served half as many
  pages a second on two CPUs. The server now builds its runtime before any
  other thread allocates and waits up to 1 s for the workers to start, so
  each takes an arena of its own when there are enough. With
  `MALLOC_ARENA_MAX` set to the number of CPUs, every worker has its own
  arena (see "Malloc arenas" in `docs/OPERATIONS.md`).

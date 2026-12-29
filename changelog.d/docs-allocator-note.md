### What was measured for other allocators and more arenas
- **Docs.** `docs/PERFORMANCE.md`, "Allocators tried": soaks and page runs
  of glibc with 2, 4 and 8 arenas, a fixed mmap threshold, mimalloc and
  jemalloc. It covers why mimalloc was not taken (it held 180 to 410 MiB
  more resident) and for whom `MALLOC_ARENA_MAX=4` is worth it. Each
  figure is from a single run.

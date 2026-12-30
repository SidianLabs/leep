### The server allocates with jemalloc on Linux
- **Changed.** On Linux, `leep-server` allocates its own memory with
  jemalloc (ADR 0159), with four arenas, so that many agents landing at
  once no longer wait for each other in the allocator. Set
  `_RJEM_MALLOC_CONF` in the server's environment to change jemalloc's
  settings. macOS and Windows keep the system's allocator, and the C
  libraries the server links keep glibc's malloc.
- **Changed.** `leep_malloc_bytes` adds jemalloc's figures to glibc's, and
  the trim that `--malloc-trim-bytes` paces also purges jemalloc's unused
  pages. Both exist only with glibc: a server built for musl allocates
  with jemalloc without the figures or the trim.
- **Docs.** Building the server on Linux needs `make` and a C compiler, and
  an arm64 build for kernels with pages larger than 4 KiB must set
  `JEMALLOC_SYS_WITH_LG_PAGE` (OPERATIONS.md, "Malloc arenas").

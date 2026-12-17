### The server gives freed memory back and shows what its caches hold
- **Added.** `leep_derive_cache_bytes`, `_entries` and `_limit_bytes` per
  cache, `leep_pack_cache_bytes` and `leep_malloc_bytes{state}`, so a server
  whose caches are filling can be told from one that leaks.
- **Changed.** On Linux with glibc the server gives freed memory back to the
  kernel once more than `--malloc-trim-bytes` (64 MiB) is free; `0` turns it
  off. Freed memory malloc kept was most of a busy server's growth.
- **Tests.** The soak judges what the server holds outside its bounded
  caches per land (`--max-held-kib-per-land`), and runs with a 64 MiB
  derive cache (`--derive-cache-mib`). With `--no-fail-fast` its checks go
  on after one fails.

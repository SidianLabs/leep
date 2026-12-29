### The background repack gives its caches back
- **Fixed.** The background repack reads through derive caches of its own.
  They kept what they held for as long as the server ran, always had the
  default budget (516 MiB) whatever `--derive-cache-bytes` said, and no
  metric showed them. They now follow `--derive-cache-bytes`, are dropped
  once no repack has walked the store for five minutes, and show in the new
  gauge `leep_repack_walk_cache_bytes`.

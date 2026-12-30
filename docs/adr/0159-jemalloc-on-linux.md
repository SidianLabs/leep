# 0159. jemalloc allocates the server's memory on Linux
Status: Accepted
Date: 2026-12-29

## Context
On Linux the server allocated with glibc's malloc, held to two arenas
(`mallopt(M_ARENA_MAX, 2)`, OPERATIONS.md, "Malloc arenas"). glibc gives a
thread an arena and takes that arena's lock for each allocation, so with
more workers than arenas the workers wait for each other whenever they
allocate. Many agents landing at once spend much of their time there.
More arenas (`MALLOC_ARENA_MAX=8`) removed most of that wait, but every
50-minute soak with them held more memory than the soak allows: glibc keeps
freed memory in each arena, and gives back only what lies at an arena's end
or what `malloc_trim` finds.

jemalloc gives each thread a cache of small allocations that it takes
without a lock, and spreads threads over a few arenas. An earlier trial
loaded it with `LD_PRELOAD`, without the trim, and also ended over the
soak's bound.

## Decision
1. **On Linux, `leep-server`'s global allocator is jemalloc**
   (`tikv-jemallocator` 0.6.1, jemalloc 5.3), set in `main.rs`. Only the
   binary sets it, so its library, its tests and the other Leep programs
   keep the system's malloc. macOS and Windows keep the system's
   allocator: nothing was measured there. jemalloc's symbols are prefixed
   (`_rjem_`), so the C code the server links (zstd, SQLite) still uses
   glibc's malloc, and `limit_malloc_arenas` and the spread of the
   workers over glibc's arenas stay for it.
2. **Four arenas, compiled in** (`narenas:4`, jemalloc's `malloc_conf`).
   jemalloc's default, four per CPU, kept more memory in partly used pages
   in soaks, and was no faster with many clients landing at once. The
   choice was made on a machine with 8 CPUs. An operator changes it, or any
   other jemalloc setting, with `_RJEM_MALLOC_CONF` in the server's
   environment (jemalloc's `MALLOC_CONF` syntax), which jemalloc reads after
   the compiled-in setting, so it wins.
3. **`leep_malloc_bytes` keeps its name and its two states**, and adds
   both allocators. `used` is jemalloc's `stats.allocated` plus glibc's
   `uordblks + hblkhd`. `free` is what jemalloc holds freed: the unused
   part of its active pages (`stats.active - stats.allocated`) and its dirty
   and muzzy pages (`stats.arenas.<all>.pdirty` and `pmuzzy`), plus glibc's
   `fordblks`. Reading them refreshes jemalloc's statistics (`epoch`).
   This needs jemalloc's statistics, built in with the crate's `stats`
   feature. A statistic that cannot be read is logged once (WARN), and the
   figures then show glibc's malloc alone. The figures, like the trim (4),
   exist only with glibc: a musl build allocates with jemalloc without
   them.
4. **`--malloc-trim-bytes` keeps its meaning and its pacing.** Every 10 s
   the upkeep compares resident memory with `used`, and when more than the
   flag's bytes are free beyond what the last trim could not give back, it
   purges every jemalloc arena (`arena.<all>.purge`) and then calls
   `malloc_trim`. `leep_malloc_trims_total` and `leep_malloc_trim_seconds`
   count and time both together. With `0` the server does not purge, and
   jemalloc still gives back pages unused for 10 s (its dirty decay) as it
   allocates. The decay times and jemalloc's background thread were tried
   beside the purge and changed little, so they keep jemalloc's defaults.
5. **The `mallinfo2` tests stay as they are.** They run in test binaries,
   which keep glibc's malloc, and check the caches' byte counts against
   glibc's own figures. The counts model glibc's rounding
   (`leep_core::heap_size::heap`: an 8-byte header, rounded to 16 bytes, at
   least 32). jemalloc rounds to its size classes instead, with no header:
   steps of 16 bytes up to 128, then four classes for each doubling, and an
   extra page for each allocation of 16 KiB or more. Worked out from the
   size classes and averaged over every size in a range, jemalloc takes 12%
   less than the model counts for 1 to 128 bytes, and more above that: 5%
   more for 129 bytes to 1 KiB, 9% more for 1 to 14 KiB (and for the batch
   frame cache's frames of 200 bytes to 3 KiB), 18% more for 16 to 64 KiB,
   and 9% more above that. Under jemalloc the caches can therefore hold up
   to about a tenth more than they count. The model is not changed for that: the soak's bounds
   (`--max-rss-over-bounds-mib`) judge the server as a whole.
6. **Licence.** The crates `tikv-jemallocator` and `tikv-jemalloc-sys` are
   MIT OR Apache-2.0. `tikv-jemalloc-sys` bundles jemalloc's C source,
   which is under the BSD-2-Clause licence (its `COPYING`) and is compiled
   into the server. `cargo deny` judges a crate by its licence field, so
   `deny.toml` passes unchanged; BSD-2-Clause is not on its allow list.
   Whether to list it is the owner's decision. The licence requires a
   server binary that is handed out to carry jemalloc's copyright notice
   and licence text; the repository has no file of third-party notices
   yet, so release archives do not carry it today.
7. **Building.** `tikv-jemalloc-sys` runs jemalloc's `configure` and `make`
   in its build script, so building the server on Linux needs `make` and a
   C compiler; the crate ships `configure`, so autoconf is not needed.
   jemalloc's page size is fixed when it is built: `configure` detects the
   build machine's page size, and a cross build assumes 4 KiB. A server
   built that way refuses to start on a kernel with larger pages, as some
   arm64 kernels use (16 or 64 KiB). A release build for such machines
   must set `JEMALLOC_SYS_WITH_LG_PAGE=16` (64 KiB, which also runs on
   smaller pages, at some memory cost), or the target's page size; nothing
   in the repository sets it today, `scripts/release.sh` included. Only
   x86_64 Linux with glibc has been built and measured with jemalloc;
   arm64 and musl builds have not been tried.

## Consequences
- Many clients landing at once no longer wait for each other in the
  allocator, and the server spends less processor time for the same work.
- The server has a C dependency built from source on Linux, and its
  release builds for arm64 must choose the page size (7).
- `MALLOC_ARENA_MAX`, `MALLOC_MMAP_THRESHOLD_` and other glibc tunables now
  reach only the C libraries' allocations; `_RJEM_MALLOC_CONF` tunes the
  server's own.
- Memory figures measured with glibc before this change (OPERATIONS.md,
  "Malloc arenas") no longer describe the server's own allocations.

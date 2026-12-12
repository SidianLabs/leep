### CI measures storage at rest against Git
- **Tests.** The `perf` job runs `scripts/storage-aged.sh`: Leep's history
  plus 2,000 seeded edits landed as 400 warmed heads, aged with search
  retention lapsing before and after the first seal, then `gc` and
  `VACUUM FULL`. It fails when either order is above twice Git's
  `repack -adf` size, when `verify --full` is not clean, or when expiry
  did not run. Measured 1.92 to 1.94 times on Postgres
  (`docs/PERFORMANCE.md`, "Aged storage at rest").

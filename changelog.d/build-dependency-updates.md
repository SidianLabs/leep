### Dependency updates
- **Changed.** 19 dependency updates, among them `zstd` 0.14 (zstd 1.6.0),
  `object_store` 0.14, `sqlx` 0.9.1, `tokio` and `hyper`. Stores and backups
  written by the old build read, verify and restore with the new one, and the
  other way round. Changeset, tree and blob ids do not change. Pack ids are
  hashes of compressed bytes, so the first `leep-server repack --full` after
  the upgrade rewrites every pack once.
- **Changed.** `deny.toml` allows the BSD-2-Clause licence, and no longer
  ignores RUSTSEC-2026-0194 and RUSTSEC-2026-0195, which the new `quick-xml`
  fixes.

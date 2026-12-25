### A new store counts what squashes hold from the start
- **Changed.** A server that starts on a new store (no changesets, refs or
  ref log entries) sets the `squash-held-complete-v1` marker itself, so
  merges count what a squash holds without a first
  `leep-server index-squash-holds`. A store that held anything before is
  never marked at start; it still needs that step once (ADR 0129,
  amendment of 2026-12-25).
- **Changed.** `leep-server restore` does not count that marker when it
  checks that the store is empty, and drops it before it copies a snapshot,
  so the store has the marker afterwards only if the snapshot had it.
- **Docs.** DEPLOY.md, QUICKSTART.md and the run-leep-locally skill no
  longer tell a new operator to run `index-squash-holds`.
- **Tests.** `check_new_store_contract` runs on memory, SQLite and
  Postgres.

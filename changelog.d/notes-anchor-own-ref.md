### Notes anchor where the writer is
- **Fixed.** `leep note add PATH` falls back to the working copy's base
  when its ref lacks the path, and the MCP `leep_note_add` now sends the
  ref it last landed on and that changeset, so a note on a file that exists only on the writer's review ref
  no longer gets 400 "note anchor is not a file or directory" (wave 8)
  (ADR 0115).
- **Fixed.** `leep note list` and `leep note show` judge staleness at the
  working copy's base by default, and `leep_notes` at the changeset it last
  landed, so a fresh note on a review-ref file is no longer STALE at once.
  `GET /v1/notes?ref=` and `GET /v1/notes/{id}?ref=` take a changeset id as
  well as a ref; clients fall back to the old answer on older servers.
- **Added.** Notes on a planned path (`note add PATH --planned`, MCP
  `planned: true`, anchor type `planned`): anchored before the path exists,
  listed with the path's notes, never stale. Notes on a ref (`--on-ref`,
  type `ref`, stale once the ref is gone) and on a review request
  (`--review`, type `review`, stale once it closes), listed with
  `note list --on-ref` / `--review` (`anchor_ref=` / `review=`).
- **Changed.** Migration 0013 (SQLite and Postgres) gates the new anchor
  types: older servers refuse the migrated database, and an unmigrated one
  refuses the new types.
- **Tests.** The wave-8 400 and STALE reproduced over HTTP and through the
  MCP tools; a writer behind `main` anchors at `main`'s copy, so its owner
  may endorse the note; planned, ref and review anchors; the store contract on memory,
  SQLite and Postgres; the CLI's candidates, flags and older-server fallback.

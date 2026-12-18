### `leep status` counts the notes on your changed files
- **Added.** With changes in the working copy, `leep status` prints how
  many open notes are on the changed files or the directories above them,
  and the command that lists them (`2 notes on changed files: leep note
  list src/a.rs`). `leep --json status` carries `notes` (id, path, kind,
  trust, stale, endorsed; no titles). It asks once, waits at most 2 s, and
  shows nothing when the server is offline, slow or older. Past 100
  changed files, or 384 paths and directories above them, it asks about
  the first that fit and says how many. Odd file names are shell-quoted in
  the hint.
- **Added.** `GET /v1/notes` takes `path` up to 100 times and lists the
  notes on any of them, with at most 384 paths and directories above them
  in all (400 past either). A server from before refuses a repeated `path`
  with 400. The anchor cap keeps Postgres on the `notes_anchor` index: with
  200,000 notes, a list of 400 anchors took 1.3 ms through it, while from
  512 the planner scanned the primary key backwards over every row (47 to
  96 ms).

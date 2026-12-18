### `leep status` counts the notes on your changed files
- **Added.** With changes in the working copy, `leep status` prints how
  many open notes are on the changed files or the directories above them,
  and the command that lists them (`2 notes on changed files: leep note
  list src/a.rs`). `leep --json status` carries `notes` (id, path, kind,
  trust, stale, endorsed; no titles). It asks once, waits at most 2 s, and
  shows nothing when the server is offline, slow or older. Past 100
  changed files, or 2,048 paths and directories above them, it asks about
  the first that fit and says how many. Odd file names are shell-quoted in
  the hint.
- **Added.** `GET /v1/notes` takes `path` up to 100 times and lists the
  notes on any of them. A server from before refuses a repeated `path`
  with 400.

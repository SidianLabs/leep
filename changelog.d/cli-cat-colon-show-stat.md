### `leep cat REV:PATH` and `leep show --stat`
- **Added.** `leep cat REV:PATH` reads a file as `leep cat REV PATH`
  does, as git writes it. The whole argument is tried as a revision
  first, and split at its first `:` only when it is not one, so nothing
  that worked before changes and a path may hold a colon. `:PATH` and
  `REV:` are refused with what to write instead.
- **Added.** `leep show --stat REV` prints, after the header, the
  per-file stat that `leep diff REV --stat` prints, against the first
  parent; with `--json`, in a `stat` field of the same shape.

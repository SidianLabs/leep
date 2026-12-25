### The history of a range of lines
- **Added.** `GET /v1/log/{id}/lines?path=P&start=S&end=E` lists the
  changesets that changed lines `S` to `E` of a file, newest first, through
  renames and merged branches, each with the range's text before and after
  it. A merge that took the range unchanged from a side is not listed, and a
  changeset reached by two branches is listed once. Pages end at `limit`,
  64 MiB read, 5 s or 4 MiB of text and carry an `after` cursor, which the
  server checks like a new request. It takes a `blame` read permit, and
  servers that have it list `line-log` in `features` (ADR 0144).

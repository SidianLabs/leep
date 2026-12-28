### `leep status` waits for a silent server 5 s at most
- **Fixed.** Each server question of `leep status` (notices, the base against
  the target ref, notes, review overlaps, the contents a rename needs, ignore
  files and the look for a commit left behind) waited for the client's whole
  request timeout, so a server that accepted connections and never answered
  held status up for minutes. They now share one limit of 5 s. Past it, or
  when the server answers a question as too busy and its `Retry-After`
  does not fit in the time left, status prints what it knows and says,
  last, that the server did not answer in time or was busy, and
  `leep --json status` has `server_late: true`.
  When a content that rename detection needs cannot be read, status shows
  the exact renames alone, instead of pairs a full answer would not give.

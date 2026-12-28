### `leep status` waits for a silent server 5 s at most
- **Fixed.** Each server question of `leep status` (notices, the base against
  the target ref, notes, review overlaps, the contents a rename needs, ignore
  files and the look for a commit left behind) waited for the client's whole
  request timeout, so a server that accepted connections and never answered
  held status up for minutes. They now share one limit of 5 s. Past it,
  status prints what it knows and says, last, that the server did not
  answer in time, and `leep --json status` has `server_late: true`.

### Shorter time limits for connections and small reads
- **Changed.** A connection the server does not take within 10 s now
  fails, and a small read (refs, a page of history, a review status,
  reviews, notes, sessions, checks, `whoami`) gives up after 60 s; both
  waited up to 300 s, so a server that was down or stuck held a command
  for five minutes. Writes, files, diffs, blame, search, blob transfers,
  filtered history and requests that ask the server to wait keep 300 s,
  so a large answer on a slow link is not cut off. The error's hint names
  the limit that passed and says to run the command again.

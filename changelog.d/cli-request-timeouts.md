### Shorter time limits for connections and small reads
- **Changed.** A connection the server does not take within 10 s now
  fails, and a small read (a ref, a ref log page, a revision resolved, a
  log page of at most 1000 entries, reviews, notes, sessions, checks,
  `whoami`) gives up after 60 s; both waited up to 300 s, so a server
  that was down or stuck held a command for five minutes. Writes, files,
  diffs, blame, search, blob transfers, larger or filtered history, the
  merge base, review status and requests that ask the server to wait keep
  300 s, so a large answer on a slow link or slow work on a large
  repository is not cut off. The error's hint names the limit that passed
  and says to run the command again; after a read it no longer says the
  request may have taken effect.

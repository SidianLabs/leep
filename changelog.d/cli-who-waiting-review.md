### Work waiting for review in `leep who`
- **Added.** `leep who` lists the sessions that landed on their review ref
  and wait for review, in their own group after the live sessions. Each
  shows the ref it landed on, the newest open request, the reviewers
  asked, how long ago, and how many other requests for it are open. An
  approved request that is not landed yet says so. A session leaves the
  group once its request is closed, and a session that landed on the
  request's own target is not listed. The newest 500 landed sessions and
  500 open requests are looked at; past that the count says "at least".
  The `PATH`, `--task`, `--principal` and `--mine` filters apply to the
  group, and `--quiet` and `--overlaps` do not show it. The lookup takes
  at most 2 s. An older server, an error or no answer prints what `who`
  printed before. `--json` keeps `sessions` as sent and adds
  `waiting_review`.

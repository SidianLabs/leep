### Work waiting for review in `leep who`
- **Added.** `leep who` lists the sessions that landed on their review ref
  and wait for review, in their own group after the live sessions. Each
  shows the ref it landed on, the request, the reviewers asked, and how
  long ago. An approved request that is not landed yet says so. A session
  leaves the group once its request is closed. The `PATH`, `--task`,
  `--principal` and `--mine` filters apply to the group, and `--quiet` and
  `--overlaps` do not show it. The lookup takes at most 2 s. An older
  server, an error or no answer prints what `who` printed before. `--json`
  adds `waiting_review`.

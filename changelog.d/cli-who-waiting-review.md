### Work waiting for review in `leep who`
- **Added.** `leep who` lists the sessions that landed and wait for review,
  in their own group after the live sessions. A session is listed while an
  open review request names the changeset it landed, whatever ref the
  request is onto. Each shows what it landed as, the ref it was declared
  for, the newest open request, the reviewers asked, how long ago, and how
  many other requests for it are open. An approved request that is not
  landed yet says so. The group prints at most 10 and counts the rest;
  `-n` does not limit it, and with `--all` each session is shown once. The
  newest 500 landed sessions and 500 open requests are looked at; past
  that the count says "at least". The `PATH`, `--task`, `--principal` and
  `--mine` filters apply to the group, and `--quiet` and `--overlaps` do
  not show it. The lookup takes at most 2 s. An older server, an error or
  no answer prints what `who` printed before. `--json` keeps `sessions` as
  sent and adds `waiting_review` (each with `more_open` when other
  requests are open) and `waiting_review_cut` when it may miss some.

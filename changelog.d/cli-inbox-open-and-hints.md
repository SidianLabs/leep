### Open review requests across the team, and where main moved
- **Added.** `leep review inbox --open` lists every open review request,
  whoever made it and whoever it waits for; `--by NAME` lists those NAME
  and its agents (`NAME/w1`) made. Both take `--all`, `--since` and `-n`.
- **Added.** On a branch, `leep status` and `leep sync` say when `main`
  has commits the base lacks, and that `leep merge main` brings them in
  (`sync` follows the target ref, so it never does); `status --json` has
  `main_ahead`.
- **Fixed.** `leep clone` says it wrote the files, not that it downloaded
  them: a warm cache downloads none. `leep who` says `(+N more)`, not
  `(+N mores)`.

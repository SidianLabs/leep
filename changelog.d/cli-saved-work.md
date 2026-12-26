### Discarded work is kept and can be brought back
- **Added.** `restore`, `resolve --ours|--theirs`, the `merge`,
  `cherry-pick`, `revert` and `restack` aborts, `checkout --force` and
  `reset --hard --force` keep a copy of the uncommitted work they discard
  in `.leep/saved/` (private to the working copy, never sent to the
  server), and say `kept a copy of N discarded files: leep saved restore
  N`; `--json` adds `saved`. A file over 64 MiB is named; `restore`,
  `resolve` and the aborts stop for it unless `--discard-unkept`.
- **Added.** `leep saved` lists the copies; `leep saved show N`, `leep
  saved restore N [PATH...]` (`--force` keeps what it overwrites first)
  and `leep saved delete N...|--all`. Older copies left by a failed apply
  are listed and can be deleted, but never age out (ADR 0146).
- **Fixed.** `restore --source REV PATH` no longer writes over an ignored
  file without a word: like a new file, it needs `--force`, and is then
  kept and named as discarded. A file it writes is looked at again just
  before the write, and one changed meanwhile stops it.

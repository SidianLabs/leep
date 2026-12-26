### Discarded work is kept and can be brought back
- **Added.** `leep saved` lists the copies of uncommitted work kept in
  `.leep/saved/` (private to the working copy, never sent to the server);
  `leep saved show N`, `leep saved restore N [PATH...]` (`--force` keeps
  what it overwrites first) and `leep saved delete N|--all`. Older copies
  left by a failed apply are listed and can be deleted, but never age out
  (ADR 0146).

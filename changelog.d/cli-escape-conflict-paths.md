### Conflict lists keep every file name on its own line
- **Changed.** The conflicted files that `leep land` and `leep sync` list,
  and the files named in land messages (uncommitted changes not landed,
  conflicts while files are uncommitted, what a server's copy also
  changes), print control characters and Unicode direction and
  line-separator controls escaped, as `log`, `show` and `status` do. Where
  a name prints escaped, the hint shows `leep cat <id> PATH` instead of a
  command that would name no file. `--json` is unchanged.

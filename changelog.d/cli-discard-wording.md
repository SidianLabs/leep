### Discarded work is named
- **Changed.** `leep checkout --force`, `leep restore` and
  `leep resolve --ours|--theirs` print a `discarded uncommitted PATH` line
  for each path whose uncommitted content they throw away (20 at most, then
  a count), and `--json` adds `discarded` with every path. Before,
  `checkout --force` named none, `restore` said only "restored", and
  `resolve` replaced a hand edit without a word.
- **Fixed.** The refusal on a dirty working copy no longer tells `switch`,
  `merge`, `rebase` or `bisect` to "pass --force", which they do not take;
  `init` no longer says "use --force" for a file in the way. `checkout`
  and `reset --hard` name their own flag.
- **Fixed.** `leep sync --no-rebase --discard` remembers the commit it
  leaves, so `leep branch --left` lists it.
- **Changed.** After a land carries conflicting changes, the hint says that
  `leep restore PATH` drops your uncommitted version for good.

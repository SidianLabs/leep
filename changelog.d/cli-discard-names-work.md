### Discarded work is named
- **Changed.** `leep checkout --force`, `leep restore` and
  `leep resolve --ours|--theirs` print a `discarded uncommitted PATH` line
  for each path whose uncommitted content they throw away (20 at most, then
  a count), and `--json` adds `discarded` with every path. A file whose
  executable bit or link is taken away counts too. When one of them fails
  part way, or cannot save the working copy's state after its writes, the
  error names what it had already thrown away (also as `discarded` in the
  `--json` error). Before, `checkout --force` named
  none, `restore` said only "restored", and `resolve` replaced a hand edit
  without a word.
- **Fixed.** The refusal on a dirty working copy no longer tells `switch`,
  `merge`, `rebase` or `bisect` to "pass --force", which they do not take;
  `init` no longer says "use --force" for a file in the way. `checkout`
  and `reset --hard` name their own flag. `sync` no longer says "add
  --force" for files edited while it downloaded, and `init` and `clone` say
  only to move a file in the way, with no working copy to commit it in.
- **Fixed.** `leep sync --no-rebase --discard` remembers the commit it
  leaves, so `leep branch --left` lists it.
- **Changed.** After a land carries conflicting changes, the hint says that
  `leep restore PATH` drops your uncommitted version for good.

### Exit 5 answers count the paths in conflict
- **Added.** With `--json`, every exit 5 answer, a stop on conflicts and
  an error alike, carries `conflicted_count`: the number of paths the
  working copy records as in conflict after the command. 0 means there is
  nothing to resolve, as after a refused `land --squash` in a clean
  working copy. It is absent when the command could not read the working
  copy's state (another `leep` held its lock). `leep apply` keeps its own
  `unresolved` list of paths beside it.

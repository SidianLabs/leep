### Restack takes what merge's refusal names
- **Fixed.** `leep restack` refused a ref built on one that was itself
  restacked and squashed: the server's squash rows named the first squash
  and an equal tree the later one. It now pairs trees as `leep merge`
  does, only among the branch's commits outside the counted base's
  history, and holds both: an equal tree above where the rows end, or one
  off their line, such as a merged ref the target holds. Its first line
  says which. The restack a merge's refusal prints now copies the commits
  that refusal names.
  When the target has since reverted the squash that holds the lower
  ref's commits, restack says so as `leep merge` does (`reverted_squash`
  in `--json`), and equal trees that pair up in more than one way above
  the squash rows' commit stop it as they stop a merge.

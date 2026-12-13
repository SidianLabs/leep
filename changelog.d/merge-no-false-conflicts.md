### Merges conflict only where the sides really disagree
- **Fixed.** A line both sides changed the same way no longer makes the lines
  next to it conflict: the three-way text merge that `merge`, `rebase`,
  `land`, `sync`, `cherry-pick`, `revert` and `stash apply` share (and the
  review carry check, ADR 0089) merges each conflict region again line by
  line, and keeps markers only on regions that are still disputed.
- **Fixed.** After a criss-cross (both lines merged the same work at
  different points), a file one side never touched afterwards takes the
  other side's version instead of a "no text merge" conflict
  (ADR 0071 amendment: a virtual base settles a side that only holds a
  base's file).
- **Fixed.** Under the `strict` land conflict policy, a file both sides
  changed identically is no longer a conflict.
- **Added.** `leep resolve --ours PATH...` and `--theirs PATH...` take a
  conflicted file whole from the `<<<<<<<` or `>>>>>>>` side of its markers
  and mark it resolved; working copies record both sides of each conflict
  for it.
- **Tests.** Merge, rebase (both policies) and land cases for a file or hunk
  one side left alone, identical edits, identical additions and deletions,
  a criss-cross case, the randomized criss-cross oracle, and CLI tests for
  `resolve --ours/--theirs` after land, sync and merge.

### Land a branch as one changeset
- **Added.** `leep land --squash --ref main -m "..."` lands the branch the
  working copy is on as one changeset that has exactly the branch head's
  files. If `main` has moved, the server rebases it; `--exact` refuses
  instead. It refuses when the working copy is not at the branch's head,
  keeps the branch's `Co-Authored-By` trailers, and leaves the working copy
  on `main`. It replaces the `reset` and `commit` steps,
  which could silently revert others' work on a moved base.

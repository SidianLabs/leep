### Branches stacked on a squashed branch
- **Fixed.** `leep merge REF` and `leep land --squash` no longer drop,
  without a word, a commit that undoes part of a review ref the branch was
  started on and that has since landed as a squash. When the target holds
  the branch up to a commit as a squash with the same tree, and the branch
  changed back since a line or a file that commit brought, they stop with
  exit 5 before changing anything, name the paths and print the commands
  that copy the branch's own commits onto a new ref. `--against-old-base`
  goes on as before. On a server that counts what squashes hold,
  `leep land --squash` refuses such a branch and says to merge the target
  first.
- **Added.** `/v1/merge-base` and `leep --json merge-base` also answer
  `bases` (counting squashes), `squash` and `squashes_counted`.
- **Docs.** CLI.md and OPERATIONS.md say what to do with such a branch.
  OPERATIONS.md's migration step 6 now says that only `leep merge` counts
  squashes.

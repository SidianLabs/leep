### Branches stacked on a squashed branch
- **Fixed.** `leep merge REV` and `leep land --squash` no longer drop,
  without a word, a commit that undoes part of a review ref the branch was
  started on and that has since landed as a squash, where the client can
  see it: when the target holds the branch up to a commit as a squash with
  the same tree. They merge the paths in between both ways first, and when
  the old base would lose a line, a file or a mode the branch set since,
  they stop with exit 5 before changing anything, name the paths and print
  the commands, quoted for the shell, that copy the branch's own commits
  onto a new ref. `--against-old-base` goes on as before. On a server that
  counts what squashes hold, `leep land --squash` refuses such a branch and
  says to merge the target first. `leep merge` of a branch the target
  already holds whole stops too when it would bring back what the target
  reverted since, and says that nothing needs merging. The look merges
  within a budget; it took about two seconds at worst in the cases
  measured. The client cannot see a squashed ref that got more commits
  after the branch started; copy the branch's own commits then.
- **Changed.** The note `leep land --squash` prints when the server does
  not record a squash now says that a branch made on the squashed ref may
  lose a commit without a conflict when it merges the target.
- **Added.** `/v1/merge-base?squashes=1` and `leep --json merge-base` also
  answer `bases` (counting squashes), `squash` and `squashes_counted`.
- **Docs.** CLI.md and OPERATIONS.md say what to do with such a branch.
  OPERATIONS.md's migration step 6 now says that only `leep merge` counts
  squashes.

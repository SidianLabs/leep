### Undo, tag and resolve run again say what was already done
- **Fixed.** `leep undo` run again after a run cut off once its move went
  through no longer takes back its own undo: the working copy records the
  undo before sending it (`.leep/undo.json`), and the next undo of that ref
  says `entry N of REF is already taken back (entry M); nothing was done`,
  with the redo line, and exits 6. Another principal's undo of the same
  entry is not taken for it; when the server does not say who the caller
  is (no tokens, or no `whoami`), the answer says it cannot tell for
  certain. A second undo on purpose is still a redo.
- **Fixed.** When the answer to an undo is lost, undo reads the ref's log
  and says the undo was done when the log shows it, instead of that it may
  or may not have been.
- **Changed.** Undo says which entries it took back before the reads that
  follow its move, so a run cut off in them has said what it did; the way
  the ref went and how many changesets leave it follow on the next line.
- **Fixed.** `leep tag NAME` where the tag already stands at the changeset
  asked for says `tag NAME already stands at ID` and exits 6, without the
  advice to delete it. At another changeset it is refused as before.
- **Changed.** `leep tag -d NAME` on a missing tag says it is already
  deleted or was never made (still exit 4).
- **Fixed.** `leep resolve PATH` on a file already resolved in the merge,
  cherry-pick or revert in progress says so and names `leep commit`
  (exit 6); a path never in conflict is refused as before.

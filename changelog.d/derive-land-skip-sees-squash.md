### Lands no longer lose a change a branch held through a squash
- **Fixed.** A land lost a change, without a conflict or a note, when a
  branch took that change in through a squash (`leep land --squash` onto
  the branch, ADR 0129), then reverted it, then picked it again: the land
  left the pick out as a copy of a change the target already had,
  because it looked for the change only in the branch's own history, and
  a squash holds what it squashed outside its history. This happened
  from the change that lands a pick made on a parent holding the change
  (628e5920) until this fix; before 628e5920 every such pick was left
  out, squash or not. The check now reads the squash's `squash-of-v1`
  row, and the rows of squashes inside it, so the pick lands or
  conflicts. Where a row
  cannot be read, or a changeset it names was swept, the pick replays.
  A squash made by a server older than ADR 0129 has no row and is still
  not seen.

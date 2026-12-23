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
  conflicts. Where a row cannot be read, the pick replays. A squash made
  by a server older than ADR 0129 has no row and is still not seen.
- **Added.** A squash stores the author, time and message hash of each
  changeset it holds, in a new `squash-looks-v1` row written with it
  (ADR 0138), so a land still compares them once the review ref's
  commits are swept, and neither loses the change nor brings back one
  the target reverted. `leep-server index-squash-holds` writes the row
  for older squashes, and for copies an older server made, where each
  held commit is still stored or in an inner squash's row, and removes
  rows whose squash is gone; run it again once the last older server has
  stopped. A land through a squash without the row replays a pick it
  cannot judge. `verify` checks the rows.

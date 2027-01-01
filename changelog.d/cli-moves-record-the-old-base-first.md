### A move records the commit it leaves before it saves the new base
- **Fixed.** `leep switch`, `leep checkout ID` and `leep sync --no-rebase
  --discard` record the commit they leave behind with the first state they
  save, before the new base, instead of after the move. A move ended just
  after it wrote its last file keeps the commit in `leep branch --left`.
  A move refused before it wrote anything leaves the list as it was.
- **Added.** `leep status` names commits recorded as left behind and not yet
  checked against the refs (`--json`: `left_unchecked`), and the next
  `leep switch` or `leep checkout` checks them, within 1 s and only while
  the server answers, and prints the note the move would have printed. A move saves an entry as settled only after it
  has printed its note.
- **Fixed.** `leep land --squash` marks the copy as squashed before it moves
  onto what landed, so a plain `leep land` stays refused even when the land
  was ended before it saved the target ref.

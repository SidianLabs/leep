### A cut-off switch is finished by switching again
- **Fixed.** `leep switch REF` run again after a switch was cut off while
  it wrote files finishes it, to the same files, base and target ref as an
  uninterrupted switch. It was refused with the same error as every other
  command.
- **Fixed.** `leep checkout ID`, `leep sync` and `leep land`, when they
  finish a cut-off switch, move the copy to the switch's ref. Before,
  `leep checkout ID`, as the error advised, left it targeting the old ref
  with the new ref's files.
- **Changed.** The error after a cut-off checkout names the command that
  was cut off (switch, sync, land or checkout) and the one line that
  finishes it. `.leep/state.json` gains the optional `materializing_for`;
  older versions ignore it, and a file without it reads as before.
- **Changed.** `leep status` lists the changes while a checkout or a
  carry of changes is cut off, with the error as a note above them and a
  note that it cannot tell the cut-off command's files from your edits;
  `--json` adds `cut_off`. It refused before.
- **Fixed.** Finishing a cut-off checkout keeps an edit made since to a
  file the move does not change; it refused it as one the move would
  overwrite.
- **Fixed.** A switch or checkout records a commit it leaves on no branch
  before it asks the server whether anything still reaches it. A failed
  question, or a Ctrl-C while a busy server made it wait, left the commit
  recorded nowhere. `leep branch --left` asks again about such a record, and
  lists it or drops it.

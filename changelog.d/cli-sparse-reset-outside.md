### A soft reset in a sparse working copy keeps what it cannot see
- **Fixed.** `leep reset REV` without `--hard` in a sparse working copy is
  refused when the base and REV differ outside the prefixes, naming those
  paths, with nothing changed. Before, it went on, and the next commit
  (a squash by hand, say) silently left out every change there. Widen the
  copy first with `leep checkout @ --add-prefix PATH`, or squash with
  `leep land --squash`. A reset where nothing outside differs goes on as
  before.

### Small fixes found by a small team
- **Fixed.** `leep land --squash` of a branch whose one commit is its own
  squash (same message, made in the same second) no longer claims it or
  prints the note that the server does not record what a squash holds.
- **Fixed.** A path given to `leep log`, `show` or `provenance` as their
  revision gets the `--path` hint when the target ref holds it, so a
  sparse copy gets it for a path outside its prefixes too; before, only a
  path on disk did.
- **Fixed.** `leep review show` on a target that requires no review
  listed a path a second time, without its counts, and left out the line
  saying no review is required; each path is now listed once.
- **Changed.** `leep review request --to NAME` says of a reviewer with no
  live session that the request waits until whoever uses that token runs
  `leep review inbox`, words that fit a person as well as an agent.
- **Fixed.** After `leep restack`, the overlap notice no longer names the
  ref the copy was restacked from while the copy is on the new ref and
  the old ref has not moved since; other refs are still named, and so is
  the old one once more lands on it.
- **Fixed.** A land that stops on conflicts speaks of reviews only when
  the target requires them.
- **Fixed.** `leep-server index-reviews` and `index-squash-holds` read
  only the metadata store and no longer ask for `LEEP_BLOBS`; were one to
  ask for a blob, its error says that this is a bug in leep-server to
  report, and that the step that failed marked nothing complete.
- **Fixed.** A revision or ref name with a `.` or `..` part, such as
  `../other/a.txt` from a subdirectory, is an unknown revision (exit 4);
  before, it was sent, and the URL took the part as a move to another
  path, so leep asked for a login or answered about another ref.
- **Fixed.** The `--path` hint quotes a path that a shell would split.
- **Fixed.** A land that stops on conflicts asks the server about reviews
  once and briefly, so a slow server no longer holds up the report.
- **Added.** `leep clone --profile NAME` holds and follows a sparse
  profile, as `leep init --profile` does.

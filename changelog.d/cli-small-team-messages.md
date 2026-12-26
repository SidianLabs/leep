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

### The CLI says what it is doing where it was easy to miss
- **Changed.** `leep review show` of a change whose land adds more than
  it starts with what that land still needs (`To land on main: 3 of the
  5 changesets it adds still need review`), and the changeset's own
  state says it is that changeset's alone.
- **Changed.** A request with no answer after 10 s says so once on stderr
  where stderr is not a terminal, too; a terminal still gets the line
  every 10 s. Never with `--json`.
- **Fixed.** `leep restore` of a conflicted file that holds only its
  committed content (a link the merge left as it was) no longer calls it
  discarded uncommitted work or keeps a copy, and a restore of a
  conflicted path says that it settles the conflict (`settled` in
  `--json`).
- **Added.** `leep switch -c NAME` and `leep workspace add -c NAME`, with
  no start named, from a working copy on a ref other than `main` say the
  new branch is stacked on that ref and how to start it from `main`
  instead (`stacked_on` in `--json`). Nothing is said where there is no
  `main`.
- **Added.** `leep init --ref NEW`, where `NEW` does not exist while `main`
  has a head, warns that the working copy is empty and shares no history
  with `main`, naming `leep switch main` and `leep switch -c NEW` to run
  there;
  `leep land --create` of such work says it once more.
- **Added.** `leep search --json` names the revision searched as `rev`.
- **Docs.** `review inbox --json`'s `next` is documented.

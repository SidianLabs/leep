### Reviews cover the whole change a land adds
- **Fixed.** `leep review request` asked about the tip only, so the stack
  entries and merged branches below it went unreviewed and the land was
  then refused. A request now lists every changeset a land would add
  (`It covers the N changesets (M merges) ...`) and, with no `--to`, asks
  the owners of what still waits in any of them.
- **Fixed.** `leep review show` shows each of those changesets with its
  review state, and its stat and `--diff` run from where the change leaves
  the ref, so the reviewer sees everything the land brings.
- **Changed.** `leep review approve` with a request (or `--ref`, or an open
  request for the changeset) also approves the changesets below it that the
  land adds and that are not approved yet; `--tip-only` approves just the
  one named. Refusals are reported per changeset and exit 1.
- **Changed.** `leep land` prints the full changeset id.
- **Changed.** `leep checks ref` on a ref that requires no checks says why it
  has no known-good ref and who can add required checks.
- **Tests.** An end-to-end run with a stack and a merged branch on a
  protected ref (tip-only approval refused, request approval lands), and
  unit tests of the range, approval and checks output.

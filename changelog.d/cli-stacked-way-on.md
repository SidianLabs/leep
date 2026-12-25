### Refusals name restack first when the target holds part of the branch
- **Changed.** When the target shows that it holds part of the branch, by
  the server's squash rows or by a changeset with the tree of one of the
  branch's commits, `leep land --squash` refusals (the target counts a
  squash of the branch, `--exact` with the target moved, a conflict with
  what landed) print the `leep restack` to run first and `leep merge`
  second. The evidence is what the command's own look read already. Before
  it prints the restack, the refusal reads the target's last 200
  changesets once (and makes a merge base when it finds a revert) for a
  revert of that squash: if the target reverted it since, the refusal says
  so, and what each way does, instead of that the target holds it. Every
  other refusal keeps `leep merge main`, and adds that a branch started on
  a review ref that has landed since takes `leep restack --onto main
  --after ID` instead. The refusal of equal trees that pair up in more
  than one way names `leep restack --after ID`, with ID the last commit of
  the branch whose changes the target holds. Commands in these refusals
  quote ref names for the shell. docs/CLI.md has a short section,
  "Stacked branches", and CLAUDE.md's "On exit 5" line says to do what the
  refusal prints.
- **Fixed.** `leep restack` notes a reverted squash found by its tree too,
  as it does one the server's rows count (`reverted_squash` in `--json`).

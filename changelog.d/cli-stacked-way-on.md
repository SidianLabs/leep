### Refusals name restack first when the target holds part of the branch
- **Changed.** When the target shows that it holds part of the branch, by
  the server's squash rows or by a changeset with the tree of one of the
  branch's commits, `leep land --squash` refusals (the target counts a
  squash of the branch, `--exact` with the target moved, a conflict with
  what landed) print the `leep restack` to run first and `leep merge`
  second. The evidence is what the command's own look read already, so
  the refusals cost no request more. Every other refusal keeps `leep merge
  main`, and adds that a branch started on a review ref that has landed
  since takes `leep restack --onto main --after ID` instead. The refusal of
  equal trees that pair up in more than one way names `leep restack
  --after ID`, with ID the last commit of the branch whose changes the
  target holds. docs/CLI.md has a short section, "Stacked branches", and
  CLAUDE.md's "On exit 5" line says to do what the refusal prints.

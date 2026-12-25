### Refusals on a stacked branch name restack first
- **Changed.** On a branch started on another review ref, `leep land
  --squash` refusals (the target counts a squash of the branch, `--exact`
  with the target moved, a conflict with what landed) print the `leep
  restack` to run first and `leep merge` second. A branch counts as
  stacked when its ref was created at a changeset the target does not
  hold, read from the ref log only when a squash is refused. The refusal
  of equal trees that pair up in more than one way now names `leep restack
  --after ID`. docs/CLI.md has a short section, "Stacked branches", and
  CLAUDE.md's "On exit 5" line says the same.

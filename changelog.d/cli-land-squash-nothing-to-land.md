### `leep land --squash` lands nothing when the branch is there already
- **Changed.** Run again after the branch landed (as a squash, or commit by
  commit), `leep land --squash` makes no changeset, moves nothing and exits
  0: `nothing to land: BRANCH is already on TARGET as ID`. Before, it landed
  a second changeset that changed nothing. `--json` adds
  `nothing_to_land: {landed_as}`. A branch only partly on the target still
  lands the rest.

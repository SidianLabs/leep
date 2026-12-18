### `leep land --squash` lands nothing when the branch is there already
- **Changed.** Run again after the branch landed, `leep land --squash`
  makes no changeset, moves nothing and exits 0. When the branch's head is
  in the target's history (it landed as itself): `nothing to land:
  BRANCH's head ID is already in TARGET's history`; a revert made on the
  target since stands. When the target has the branch's files (a squash,
  or copies): `nothing to land: TARGET already has BRANCH's files (landed
  as ID)`; if the target changed them back, the squash lands again.
  Before, it landed a second changeset that changed nothing. A branch only
  partly on the target still lands the rest.
- **Changed.** A branch with no commits of its own, or one behind the
  target, now exits 0 with the first message, where it exited 6 with
  "changes no file".
- **Added.** `--json` adds `nothing_to_land: {reason, landed_as}` and keeps
  `status: "landed"`, with `landed` the target's head and
  `squashed.changeset` null: a consumer must look at `nothing_to_land`
  first.

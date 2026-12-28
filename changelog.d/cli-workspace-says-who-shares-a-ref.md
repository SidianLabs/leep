### Workspaces say where they came from and who shares their ref
- **Added.** `leep workspace list` ends a workspace's row with `(made for
  REF)` once it is on another ref, as after a squash land points it at
  `main`, and `--json` gains `made_for`. `leep switch REF` and `leep
  workspace add` onto an existing REF add a note naming the other working
  copies of the clone already on REF, except for `main`, and
  `others_on_ref` in `--json` for every ref. Workspaces added before this
  have no `made_for`.

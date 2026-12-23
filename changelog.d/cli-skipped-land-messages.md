### Land names what it left out, and the revert that keeps it out
- **Changed.** When the server leaves a changeset of a land's stack out
  because the ref's history already has it, `leep land` names each one
  (`Skipped ID: ...`) instead of saying only that it was already on the
  ref, and lists them in `--json` as `skipped`. If the ref reverted that
  change since, the line names the revert and the `leep revert` that brings
  the change back; when every changeset was left out it says
  `Nothing new landed`. A refused `leep cherry-pick` of a reverted
  changeset gives the same hint. `leep sync` and `leep rebase` no longer
  name a revert that was itself reverted later.

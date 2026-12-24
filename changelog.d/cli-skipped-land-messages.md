### Land names what it left out, and the revert that keeps it out
- **Changed.** When the server's land answer says it left changesets of
  the stack out, `leep land` names exactly those (`Skipped ID: ...`), with
  the server's reason, instead of saying only that one was already on the
  ref; `--json` keeps the server's `moved` and `skipped` and adds
  `skipped_reverted_by`. If the ref reverted that change since, the line
  names the revert and the `leep revert` that brings the change back, and
  otherwise says how far it looked; when the answer says the ref did not
  move it says `Nothing new landed`. A refused `leep cherry-pick` of a reverted
  changeset gives the same hint. `leep sync` and `leep rebase` no longer
  name a revert that was itself reverted later, and all of them find a
  revert that landed as a copy together with the change it reverts.

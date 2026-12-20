### A land no longer folds a stack into its top, and friendlier CLI hints
- **Fixed.** A land whose stack had a changeset that clashed with the head on
  its own, while the stack merged as a whole, landed one copy of the top
  carrying every member's change under the top's message. After
  `leep rebase main` of a branch whose changes had already landed on it, that
  copy held another author's change from `main`, and that author's changeset
  was not on the branch. The server now skips a stack member that is its own
  copy of a changeset the head already has, as git skips a patch already
  upstream, so the rest replays as their own changesets with their own
  messages and authors. A stack that still merges only as a whole is
  answered as a conflict with no conflicting path, which `leep land` writes
  into the working copy for one commit under a message its author chooses
  (`--json` adds `"whole_stack": true`), and the MCP server's
  `leep_resolve_and_land` lands with an empty `resolutions` list. A stack
  whose change the head already has still lands as an empty copy, as before.
- **Changed.** Compatibility: a land answer (`POST /v1/land`, and the git mirror's
  rebase-onto) may now be `conflicts` with an empty `conflicts` list and the
  stack's change in `clean`. Clients that took an empty list to mean "nothing
  to resolve, land again" would land the same stack and get the same answer:
  commit `clean` on top of `onto` first. `leep` and `leep-mcp` of this
  version do; older ones print "0 conflicts" and their usual resolution steps,
  which also work.
- **Fixed.** After a server rebase, `leep land` says "your changes are
  unchanged" only when the copy changes no path the original did not. A copy
  that changes nothing says the head already had the change, and one that
  changes more names the extra paths.
- **Fixed.** During a conflicted `leep merge`, `leep status` named `@` (your
  own side) as "the other side". It now names the merged revision, the picked
  changeset during a cherry-pick, and the reverted changeset's parent during
  a revert.
- **Fixed.** A clean `leep merge` and `leep revert` now record `agent.model`
  and `agent.session` from `LEEP_AGENT_MODEL` and `LEEP_AGENT_SESSION` (or the
  new `--agent-model` and `--agent-session` flags), as `leep commit` does, so
  `leep provenance` counts them as the agent's work.
- **Changed.** `leep search` run by a person at a terminal (no `--json`, no
  `LEEP_AGENT_MODEL`) asks again, up to 4 times within 30 s, while the server
  sheds searches for being busy, saying so on stderr, instead of exiting 3
  after a few quick tries. Agents and scripts get the refusal at once, so a
  swarm does not multiply the load.
- **Changed.** `leep log PATH` for a path in the working copy suggests
  `leep log --path` (and `--follow`) with the path from the working copy's
  root, also from a subdirectory. `leep review request` refused
  because the working copy's target already holds the change suggests
  `--ref`.
- **Changed.** The git mirror explains a replay or land refused with no
  conflicting path instead of reporting "0 conflicting paths".

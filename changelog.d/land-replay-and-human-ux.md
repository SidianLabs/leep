### A land no longer folds a stack into its top, and friendlier CLI hints
- **Fixed.** A land whose stack had a changeset that clashed with the head on
  its own, while the stack merged as a whole, landed one copy of the top
  carrying every member's change under the top's message. After
  `leep rebase main` of a branch whose changes had already landed on it, that
  copy held another author's change from `main`, and that author's changeset
  was not on the branch. The server now answers the stack's change as a
  conflict with no conflicting path, which `leep land` writes into the working
  copy for one commit under a message its author chooses. A stack whose
  change the head already has still lands as an empty copy, as before.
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
- **Changed.** `leep search` asks again, up to 4 times within 30 s, while
  the server sheds searches for being busy, saying so on stderr, instead of
  exiting 3 after a few quick tries.
- **Changed.** `leep log PATH` for a path in the working copy suggests
  `leep log --path PATH` (and `--follow`). `leep review request` refused
  because the working copy's target already holds the change suggests
  `--ref`.
- **Changed.** The git mirror explains a replay or land refused with no
  conflicting path instead of reporting "0 conflicting paths".

### A resolution through MCP names the changeset it replaces
- **MCP.** `leep_resolve_and_land` writes `leep.rebased_from` with the
  changeset that conflicted, as `leep commit` does after a conflicted
  `leep land`. Reviews of that changeset now count for the resolution
  where the server's carry rules find its change reproduced (ADR 0085,
  0089): an approval carries across a union or rebased resolution instead
  of being asked for again, a path resolved by hand still needs review,
  and a rejection carries as an approval would. An open review request on
  the conflicted changeset closes as landed when the resolution lands, if
  the resolution reproduces its reviewed change or if the one who asked
  is the one who lands it. For the git mirror, the landed resolution
  counts as the landing of a two-way prefix ref whose tip is the
  conflicted changeset, so deleting that branch on the remote deletes the
  ref too, as after `leep commit` resolves a conflicted `leep land`.

### A resolution through MCP names the changeset it replaces
- **MCP.** `leep_resolve_and_land` writes `leep.rebased_from` with the
  changeset that conflicted, as `leep commit` does after a conflicted
  `leep land`. Reviews of that changeset now count for the resolution
  where the server's carry rules find its change reproduced (ADR 0085,
  0089): an approval carries across a union or rebased resolution instead
  of being asked for again, a path resolved by hand still needs review,
  and a rejection carries as an approval would.

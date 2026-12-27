### leep-mcp lands a review ref as one changeset
- **Added.** `leep_land_squash {ref, message}` lands a review ref on its
  target (by default `main`) as one changeset with exactly the review
  ref's tree, as `leep land --squash` does, using the CLI's own plan of the
  squash. When the target has moved the server rebases it, and the
  answer says so first with the target's new head; `exact: true` refuses
  instead when the target moved before the call looked. A repeat after a
  lost answer lands at most once, and answers `landed_earlier` when an
  earlier call's squash landed and the target has changed its files
  since. A squash refused for review lands when the same call comes again
  after the review ref is approved, without making a new one while the
  MCP server runs. Private review refs are refused by name.

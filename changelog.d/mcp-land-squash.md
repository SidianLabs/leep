### leep-mcp lands a review ref as one changeset
- **Added.** `leep_land_squash {ref, message}` lands a review ref on its
  target (by default `main`) as one changeset with exactly the review
  ref's tree, as `leep land --squash` does, using the CLI's own plan of the
  squash. When the target has moved the server rebases it, and the
  answer says so first with the target's new head; `exact: true` refuses
  instead. A squash refused for review lands when the same call comes
  again after the review ref is approved, without making a new one.
  Private review refs are refused by name.

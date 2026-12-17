### `rebase-onto` is held to path scopes
- **Fixed.** `POST /v1/refs/{name}/rebase-onto` now holds the new base to the
  caller's path scope (`paths` on a token, ADR 0112), as a land and a ref
  move do: 403 `out_of_scope`.

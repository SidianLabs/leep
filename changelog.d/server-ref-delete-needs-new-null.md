### A ref is deleted only when the request says so
- **Fixed.** `POST /v1/refs/{name}` took a body without `new`, or with it
  misspelled, for a request to delete the ref, and with the right `expected`
  did it. Such a body is now 400 (``missing field `new` ``) and nothing
  moves. A delete is `"new": null`, which every version of `leep`,
  `leep-mcp` and `leep-git` sends. A client of your own that leaves `new`
  out to delete a ref, as a JSON library that drops nulls would, must now
  send it.

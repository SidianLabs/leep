### MCP answers after a team trial
- **Changed.** `leep_resolve_and_land` says the changeset it lands is a
  new one in place of the one that conflicted: a landed, stopped or new
  conflict answer adds `replaces` and `review_note`, and a refused land ends
  with the same note, which says a ref that requires review needs a review
  of the new changeset for the paths resolved by hand. An answer from an
  earlier land of the same request names the changeset that landed.
- **Fixed.** Review request lines show delegated names such as
  `alice/m1` and logins such as `github:ada` instead of `?`; names with
  other characters still show as `?`, and a name past 120 bytes shows its
  two ends.
- **Docs.** MCP.md and ADR 0096 no longer say a conflict report is not an
  error: it is `isError: true` (ADR 0009), a stopped land is not. MCP.md
  lists `leep undo` among what only the CLI does.

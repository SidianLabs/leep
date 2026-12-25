### `leep land --check` says what a land would do
- **Added.** `leep land --check` and `leep land --squash --check` ask the
  server what the land would answer now, and land, store and move nothing
  (ADR 0060 section 3): exit 0 when it would land or has nothing to land,
  5 on a conflict (no markers written), 1 when it would be refused, with
  the land's guidance. `--json` adds `"check": true` and `"would"`. A
  squash is made locally and sent, not stored. A server without
  `land-check` is never sent the land instead.

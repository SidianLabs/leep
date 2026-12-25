### Overlap notices leave out files main already has
- **Server.** A `review_ref` notice, and `GET /v1/refs/{name}/overlaps`,
  no longer count a shared file whose content and kind the default ref's
  head already has as the other review ref has it: work that reached main
  without its history (a hand resolution through `leep_resolve_and_land`, a
  cherry-pick) stops being named. The comparisons run after the notices are
  worked out, at most 64 files per answer, each side in one batched read,
  until 40 ms of a land's 50 ms (500 ms for the GET); a file past that,
  whose lookup fails or that was not compared in time still counts (ADR 0140, amendment of 2026-12-25).

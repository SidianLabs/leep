### Overlap notices leave out files main already has
- **Server.** A `review_ref` notice, and `GET /v1/refs/{name}/overlaps`,
  no longer count a shared file whose content and kind the default ref's
  head already has as the other review ref has it: work that reached main
  without its history (a hand resolution through `leep_resolve_and_land`, a
  cherry-pick) stops being named. At most 64 files are compared per answer;
  a file past that, or whose lookup fails, still counts (ADR 0140,
  amendment of 2026-12-25).

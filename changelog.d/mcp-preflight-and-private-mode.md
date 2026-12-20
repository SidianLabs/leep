### Pre-flight stops on every notice about the files; principals and landed notices in order
- **Fixed.** The MCP pre-flight check stops a land on every notice about
  the files it changes, also one a context pack or an earlier result
  already listed. `leep-mcp` sends `Leep-Notice-Stops: all`, and the
  server then puts every notice that stops a land of the request's own
  files in the answer, said before or not. Before, an agent that ran
  `leep_task_start` could land over another session's claim. Changed work
  on a file another live session claims or edits is now stopped again
  each time; land it with `force: true` once agreed. A possible duplicate
  of the task still stops once.
- **Fixed.** A possible duplicate that also claims or edits one of my
  files is two notices, the duplicate and the claim (or `same_file`), in
  answers and in a context pack's `in_flight`. Before, the claim was
  folded into the duplicate and never said.
- **Fixed.** `leep-mcp` prints principals such as `orch/c4` or
  `github:ada` by name in `leep_task_start`, context packs, notices and
  stop lists, instead of `?`.
- **Fixed.** The CLI no longer prints a `[landed]` notice about a
  changeset the working copy's base already holds (the base, or an
  ancestor of it, as after a `sync`); held ones are dropped too.
- **Changed.** `leep status` in a checkout marked private asks the server
  for no notes on the changed files.
- **Docs.** ADR 0096 amendment "The pre-flight check reads every notice on
  its files", `docs/MCP.md`, `docs/ARCHITECTURE.md`, `docs/HTTP-API.md`.
- **Tests.** `preflight_stops_over_a_claim_listed_by_task_start`,
  `preflight_stops_each_land_on_another_agents_file`,
  `a_duplicate_that_claims_my_file_is_two_notices`,
  `principals_keep_their_slash`,
  `status_in_a_private_checkout_asks_for_no_notes`,
  `landed_notices_about_work_the_base_holds_are_not_printed`,
  `landed_notices_the_base_holds_are_stale`, `held_notices_can_be_dropped`.

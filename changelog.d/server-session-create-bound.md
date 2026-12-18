### End-to-end session tests no longer depend on a 250 ms write
- **Tests.** A changeset create waits at most 250 ms for its session update
  and drops it past that, so on a loaded CI runner `leep session show`
  right after a commit could find the commit's paths missing for good
  (`two_agents_sessions_are_visible_with_leep_who`). The end-to-end
  harness now starts servers with a hidden testing flag,
  `--debug-session-create-bound 10s`; servers started without it keep the
  250 ms bound.
- **Tests.** When an end-to-end test fails, the harness prints the last 60
  lines of each server's log it started, so a CI failure shows the
  server's side.

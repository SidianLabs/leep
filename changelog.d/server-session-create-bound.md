### End-to-end session tests no longer depend on a 250 ms write
- **Tests.** A changeset create waits at most 250 ms for its session update
  and drops it past that, so on a loaded CI runner `leep session show`
  right after a commit could find the commit's paths missing for good: a
  later commit adds only its own paths
  (`two_agents_sessions_are_visible_with_leep_who`).
  Servers the end-to-end harness starts now get a hidden testing flag,
  `--debug-session-create-bound 10s` (zero is refused); servers started
  without it keep the 250 ms bound.
- **Tests.** When an end-to-end test fails, each server the harness
  started prints the last 60 lines of its log, so a CI failure shows the
  server's side.

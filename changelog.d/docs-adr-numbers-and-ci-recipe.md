### Duplicate ADR numbers are caught; a CI recipe for small boxes
- **Added.** `scripts/check-adr-numbers.sh` fails when two ADRs share a
  number, are misnamed, or their first line names another number. CI and
  `cargo test` run it on the tree. With `--refs leep-main` it also asks the
  server which ADRs every other `review/*` ref adds, fails on a number
  this tree uses under another name, and prints the next free number: run
  it before landing a change that adds an ADR. Two refs that both take
  "the next ADR" touch different paths, so land never noticed.
- **Added.** `docs/OPERATIONS.md`, "Checking many refs on one small box":
  how an agent acting as CI keeps one build small (no incremental builds,
  no debug info, one checkout and one target dir reused across refs),
  which `leep-e2e` suites are quick (about 70 seconds) and that the
  SIGKILL crash test takes 20 minutes or more, and why a full disk is not
  a failed test.

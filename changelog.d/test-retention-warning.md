### A search retention test no longer fails at random
- **Tests.** `an_unreadable_blob_does_not_stop_the_pass` counted a log line,
  and failed when another test in the same process reached that log call
  first: `tracing` caches per process whether a call is enabled. The line is
  now checked in a test binary of its own,
  `crates/leep-derive/tests/retention_warning.rs`.

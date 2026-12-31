### How to run the tests on a box with little disk
- **Docs.** `docs/OPERATIONS.md` ("Checking many refs on one small box")
  says that `cargo test` links every test executable it selects before it
  runs any, how much a full test build of leep-server takes, and which
  lines of the small-box recipe to replace when the disk is small.
- **Tests.** `scripts/test-batches.sh` runs a package's test files a few at
  a time, deleting each batch's test executables, and only those, before
  the next; for leep-e2e it builds the binaries once and points the tests
  at them.

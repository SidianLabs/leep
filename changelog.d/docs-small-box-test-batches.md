### How to run the tests on a box with little disk
- **Docs.** `docs/OPERATIONS.md` ("Checking many refs on one small box")
  says that `cargo test` links every test executable it selects before it
  runs any, how much a full test build of leep-server takes, and gives a
  loop that runs the test files of leep-server and leep-e2e a few at a
  time, deleting each batch's test executables, and only those, before the
  next.

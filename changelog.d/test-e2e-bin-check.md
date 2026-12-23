### e2e tests name every missing binary up front
- **Tests.** With `LEEP_E2E_BIN_DIR` set, the e2e harness checks at its
  first use for all five binaries the tests run (`leep`, `leep-server`,
  `leep-git`, `leep-mcp`, `leep-soak`) and names every missing one with the
  `cargo build` command for all of them, instead of a run failing part
  way for one binary. A test checks that every binary a test runs is in
  the list.
- **Docs.** `docs/OPERATIONS.md` and `CONTRIBUTING.md` name the five.

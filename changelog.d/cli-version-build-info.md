### `--version` shows which build is running
- **Added.** `leep`, `leep-server`, `leep-git` and `leep-mcp --version` print
  the build's source and date when it was built with `LEEP_BUILD_SOURCE` and
  `LEEP_BUILD_DATE` set, for example
  `leep 0.0.1 (source f47f7c6806b9, built 2026-12-12)`, so two builds of one
  version can be told apart. Unset, they print the bare version as before.
  The `Dockerfile` takes both as build arguments; nothing runs git or reaches
  the network at build time.
- **Added.** `leep_build_info` gains a `source` label (`unknown` when the build
  was not labelled), and `leep-mcp` reports the same version in `serverInfo`.

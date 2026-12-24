### `leep-server --version` names the build
- **Changed.** `leep-server --version` says which build runs as
  `leep --version` does: `0.0.1 (source …, built …)` from
  `LEEP_BUILD_SOURCE` and `LEEP_BUILD_DATE`, or for a server built in a
  Leep checkout without them, the checkout's base,
  `0.0.1 (checkout f47f7c6806b9)`. It printed only `0.0.1` unless the
  build was labelled. The `leep_build_info` metric, the version header
  and backups are unchanged.

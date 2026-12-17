### A local build of `leep` says what it was built from
- **Added.** `leep --version` from a release build in a Leep checkout names
  the checkout's base changeset, `leep 0.0.1 (checkout f47f7c6806b9)`, so a
  stale binary can be told from a current one. `LEEP_BUILD_SOURCE` still
  wins, and builds outside a checkout print the bare version.

### LEEP_SERVER no longer silently overrides a working copy's server
- **Changed.** In a working copy whose recorded server `LEEP_SERVER` does
  not name, commands that write to the server or write working files from
  it (commit, land, switch, checkout, sync, `workspace add`, ...) refuse
  before sending anything, exit 1, JSON code `server_mismatch`, naming both
  servers. Other commands read from `LEEP_SERVER` as before after one
  warning on stderr. `--server` is always meant and no longer reads
  `LEEP_SERVER`. Addresses are compared without case, default ports or a
  trailing slash, and `https` counts for a recorded `http` (ADR 0136,
  Proposed).
- **Added.** `leep config server URL` points a working copy at its server's
  new address, after checking the address has the working copy's base.
  `leep whoami` shows the recorded server and whether `LEEP_SERVER` differs.
- **Changed.** `leep workspace add` records the origin's server.
- **Tests.** `crates/leep-cli/tests/server_mismatch.rs`; the e2e harness no
  longer passes `LEEP_TOKEN` or `LEEP_EXTRA_HEADERS` to the commands it runs.

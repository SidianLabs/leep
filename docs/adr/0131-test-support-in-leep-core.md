# 0131. Test support and clap in leep-core
Status: Accepted
Date: 2026-12-18

## Context
clap prints an option's environment value in `--help` unless the option
hides it, and Leep's binaries read store URLs, server URLs and tokens from
the environment. Every binary now hides every value
(`leep_core::help_env::hide_env_values`), and each binary's tests read all
of its help pages with sentinels set to prove it (`help_leaks`).

Both have to be reachable from `leep-cli`, which may depend only on
`leep-core` ([ARCHITECTURE.md](../ARCHITECTURE.md), "Thin clients"). The
check runs the binary, which is I/O, and `leep-core` does none.

## Decision
`leep-core` gets two features and an optional `clap` dependency:

- `clap`: `help_env::hide_env_values` and `help_env::parse`. They only
  change a `clap::Command`. `leep-cli`, `leep-server`, `leep-git` and
  `leep-soak` enable it; `leep-mcp` has no clap command and gets the
  feature through `leep-cli`.
- `test-support` (implies `clap`): `help_env::help_leaks`, `env_args` and
  `subcommand_paths`. `help_leaks` runs processes. Only `[dev-dependencies]`
  may enable it, so it is never built into a binary.

`scripts/check-test-support.sh`, run in CI, fails when a normal or build
dependency enables `test-support` (`cargo tree --locked -e
normal,build,features`). With resolver 2, a feature that dev-dependencies
enable is not enabled in a normal build, so the binaries never contain it.
To see the check bite, add `"test-support"` to the features of
`leep-cli`'s normal `leep-core` dependency and run the script: it fails
and names the path (checked when this was written).

`leep_core::redact` (URLs in messages with their userinfo and query
values replaced) is plain string handling and needs no feature.

## Consequences
- `leep-core` stays free of I/O in every normal build. The exception is
  named and checked, instead of a second crate that `leep-cli` could not
  depend on.
- A crate that wants the help check adds
  `leep-core = { workspace = true, features = ["test-support"] }` under
  `[dev-dependencies]`, never under `[dependencies]`.
- Building `leep-core` without features compiles no clap at all.

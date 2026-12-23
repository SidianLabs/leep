# Contributing to Leep

1. Read [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Its principles are
   load-bearing.
2. Anything that changes a persisted or wire format needs an ADR
   ([docs/adr/](docs/adr/)) and must follow [docs/FORMATS.md](docs/FORMATS.md).
3. Before opening a PR, run `cargo fmt --all`, `cargo clippy --workspace
   --all-targets -- -D warnings` and `cargo test --workspace` (or
   `scripts/test-all.sh`, which also runs the Postgres tests; see
   ["Running the whole test suite"](#running-the-whole-test-suite)).
   If you add or rename an alert in
   [deploy/prometheus/leep-alerts.yml](deploy/prometheus/leep-alerts.yml),
   give it a `## <AlertName>` runbook in [docs/RUNBOOKS.md](docs/RUNBOOKS.md) and
   run `scripts/check-runbooks.sh`, which CI runs too. If you add an ADR,
   run `scripts/check-adr-numbers.sh --refs main`: it fails when
   another review ref adds an ADR with the same number, and prints the next
   free one (CI and `cargo test` run it without `--refs`, on the tree
   alone). If you change
   dependencies, also run `cargo deny check` (see "Supply-chain checks").
   Running these checks for many refs on one small machine: see
   [docs/OPERATIONS.md](docs/OPERATIONS.md#checking-many-refs-on-one-small-box).
   The unit and integration tests run on Windows, macOS and Linux; the e2e,
   soak and crash tests need Linux or macOS. CI tests Linux on pull requests
   and on pushes to `main` and to review refs, and Windows and macOS nightly
   and on review refs named `review/platforms-*`
   (`.github/workflows/platforms.yml`).
4. Keep PRs to one logical change. Follow the commit, branch and PR
   conventions in [`.claude/skills/commit-and-pr/SKILL.md`](.claude/skills/commit-and-pr/SKILL.md).
   A commit made with an AI agent credits it with a `Co-Authored-By:`
   trailer, as the skill describes.
5. Anything that decodes bytes from outside (a stored row, a request body, a
   config file) gets a fuzz target; see [docs/FUZZING.md](docs/FUZZING.md).

AI agents working on this repo: follow [CLAUDE.md](CLAUDE.md) and the skills
in `.claude/skills/`.

Notable changes get a changelog fragment in the same PR:
`changelog.d/<area>-<desc>.md`, as [changelog.d/README.md](changelog.d/README.md)
describes. Don't edit [CHANGELOG.md](CHANGELOG.md) directly; fragments are
moved into it at a release ([ADR 0088](docs/adr/0088-changelog-fragments.md)). Report security problems privately as described in
[SECURITY.md](SECURITY.md).

Outside contributors sign the [Contributor License Agreement](CLA.md)
before their first PR is accepted. The maintainer reviews every outside PR.
Nothing is merged on GitHub: accepted work lands on the Leep ref `main`, and
the mirror pushes it to GitHub `main`.

Licensed under Apache-2.0; see [LICENSE](LICENSE).

## Running the whole test suite

```sh
scripts/test-all.sh
```

runs `cargo test --workspace --no-fail-fast` with nothing skipped: every
crate's unit and integration tests, the end-to-end tests in `leep-e2e`
(which run the real `leep`, `leep-server`, `leep-git`, `leep-mcp` and
`leep-soak` binaries) and the Postgres tests, against a throwaway Postgres it
starts and removes. It needs `git` and the Postgres server binaries (`initdb`,
`pg_ctl`: `apt-get install postgresql` on Debian/Ubuntu, `brew install
postgresql@16` on macOS) and must not run as root. Extra arguments go to
cargo: `scripts/test-all.sh -- --test-threads 4`. A full run takes about 75
minutes on 4 cores, nearly an hour of it in
`crates/leep-e2e/tests/crash.rs`, which kills and restarts a server many
times for each backend. While iterating, run one crate
(`scripts/test-postgres.sh cargo test -p leep-meta`) and leave the whole
suite for the end.

The pieces, for running part of it:

- **Plain `cargo test --workspace`** runs everything except the Postgres
  tests. Each test binary that has Postgres tests prints one line,
  `SKIPPED: postgres (set LEEP_TEST_POSTGRES_URL) in <binary>`, and those
  tests report `ok` without running. Missing `git` prints
  `SKIPPED: git (install git) ...` the same way.
- **Postgres tests:** `scripts/test-postgres.sh <command>` starts a Postgres
  on a free local port, runs the command with `LEEP_TEST_POSTGRES_URL` set,
  then stops and deletes it: `scripts/test-postgres.sh cargo test -p
  leep-meta`. With no command it starts one, prints the `export` line and
  how to stop it. Any Postgres 14+ you can create databases on works too:
  `LEEP_TEST_POSTGRES_URL=postgres://user:pass@host:5432/postgres`. Give it
  `max_connections` of 500: with the default of 100, 8 cores open more than
  that, and tests fail with "pool timed out while waiting for an open
  connection". The tests make and drop their own schemas and databases
  (a killed run's are dropped by a later run two days after they were
  made, when nobody is connected to them; only names that start with
  `leep_test_`, `leep_e2e_` or `leep_measure_` and end as the tests name
  them are touched);
  each test schema lives in a database of its own, so tests never wait on
  one another's advisory locks. A Postgres test that fails on a lock wait (a
  lock timeout, a deadlock, or a `note-lock` or `events-lock` refusal)
  prints, under its panic, the locks other backends held at that moment,
  each with its database and `application_name` (a test schema's name), so
  the first failure names the other side. Set
  `LEEP_TEST_REQUIRE_POSTGRES=1` to make a missing URL fail the Postgres
  tests instead of skipping them (`scripts/test-all.sh` does).
- **End-to-end tests:** `cargo test -p leep-e2e` works on its own: before
  the first test runs a binary, the tests run `cargo test --workspace
  --no-run`, so they never run a missing or stale binary. Inside a
  `cargo test --workspace` run that is a no-op; on its own, the first run
  builds the workspace once. To use binaries built elsewhere, set
  `LEEP_E2E_BIN_DIR` to their directory; it must hold all five the tests
  run (`leep`, `leep-server`, `leep-git`, `leep-mcp`, `leep-soak`), and the
  first test names any that are missing.

The suite is meant to pass every time, on a loaded machine too. A test that
fails under load and passes alone is a bug in the test (or in the code), not
something to retry: tests that need things to happen at once hold them with a
gate (see `queue_in_order` in `crates/leep-derive/src/land_batch_tests.rs`)
rather than relying on timing, and waits poll for a condition against a
deadline instead of sleeping a fixed time. To check a test for that, run it
many times while the rest of the suite runs, e.g.
`for i in $(seq 20); do cargo test -p leep-cli --test exit_codes || break; done`
next to a `cargo test --workspace`.

## Supply-chain checks

CI runs [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) with
[`deny.toml`](deny.toml) on every push and pull request
(`.github/workflows/supply-chain.yml`), and the advisory check again every
Monday. To run it locally: `cargo install cargo-deny --locked`, then
`cargo deny check`.

- **advisories:** any RustSec vulnerability or yanked version fails. An
  unmaintained crate fails only when a workspace crate depends on it
  directly. Fix with `cargo update -p <crate>` where that is enough. An
  `ignore` entry needs a reason and a remove-by date in `deny.toml`.
- **licenses:** dependencies must be under a license on the `allow` list.
  Adding a license there needs a check that it is compatible with Apache-2.0.
- **bans:** no wildcard (`*`) requirements. Internal crates carry the
  workspace version in `[workspace.dependencies]`, so a version bump moves
  those lines too. Duplicate versions of a crate only warn.
- **sources:** crates.io only; a git dependency needs an entry in `deny.toml`.

Dependabot (`.github/dependabot.yml`) opens grouped minor and patch updates
for Cargo and GitHub Actions weekly. The MSRV, `rust-version` in the root
`Cargo.toml`, equals the toolchain in `rust-toolchain.toml`; bump both
together.

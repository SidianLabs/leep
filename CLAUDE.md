# Leep: guide for agents

Leep is a server-centric, content-addressed version control system written
in Rust, built first for teams running many coding agents on one codebase
([docs/PRODUCT.md](docs/PRODUCT.md)). Read
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) before non-trivial work, and
[docs/FORMATS.md](docs/FORMATS.md) before touching anything that is
persisted or sent over the wire.

## Commands

```sh
cargo build --workspace
cargo test --workspace                       # Postgres tests skip unless LEEP_TEST_POSTGRES_URL is set
cargo test -p <crate>                        # one crate
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo bench -p leep-derive                   # criterion; LEEP_BENCH_LARGE=1 adds 100k cases; see docs/PERFORMANCE.md
```
The unit and integration tests run on Windows, macOS and Linux; the e2e,
soak and crash tests need Linux or macOS. CI runs Linux on pull requests and on
pushes to `main` and review refs. Windows and macOS run nightly, and on review refs named `review/platforms-*`
(`.github/workflows/platforms.yml`).
CI runs fmt check, `scripts/check-version.sh` (versions stay below 0.1.0),
`scripts/check-runbooks.sh`, `scripts/check-adr-numbers.sh` (no two ADRs
share a number), `scripts/check-test-support.sh` (ADR 0131), clippy with
`-D warnings`, and tests against Postgres 16
(the tests include the changelog fragment check,
`scripts/changelog-assemble.sh --check`, and the ADR number check).
A change isn't done until all of them pass locally. A change that adds an
ADR also runs `scripts/check-adr-numbers.sh --refs main` before each
land: ADR files differ by title, so two review refs that both take "the
next number" never conflict on a path, and only this catches it. It prints
the next free number.
Running the checks for many refs on one small machine (an agent acting as
CI): follow `docs/OPERATIONS.md`, "Checking many refs on one small box"
(no incremental builds, no debug info, one checkout and target dir, the
quick `leep-e2e` suites).

End-to-end tests drive the real binaries and need them built first:
`cargo build --workspace && cargo test -p leep-e2e`
(Postgres variant runs when `LEEP_TEST_POSTGRES_URL` is set).

After touching `land`, GC, a store backend or the ref log, also run the fault
sweeps and the SIGKILL crash test (`docs/OPERATIONS.md`, "Crash and fault
tests"): `LEEP_FAULT_SEEDS=300 cargo test -p leep-derive fault_tests` and
`cargo test -p leep-e2e --test crash`.
For leaks, slow drift and long-history bugs, run a soak (`docs/OPERATIONS.md`,
"Soak tests"): `cargo build --release --workspace && target/release/leep-soak`.

## Never

- Change the field order, variant order or serde attributes of `Changeset`,
  `FileChange`, `FileKind`, `TreeNode`, `TreeEntry` or `Hash`. Doing so
  rewrites every hash. Follow the `change-persistent-format` skill instead.
- Use `#[serde(tag = ...)]` on persisted types (postcard can't decode them).
- Read-then-write a ref. Refs move only through `MetaStore::cas_ref`.
- Recurse over history on the call stack. Walk iteratively; histories are
  deep.
- Make `leep-cli` depend on anything except `leep-core`, or make
  `leep-derive` depend on a concrete backend.
- Remove or rename a `/v1` API field or endpoint. Only add, using
  `#[serde(default)]` for new fields.
- Silently resolve merge conflicts on the server.
- Move Leep's `main` any other way than landing in Leep once the change's
  checks pass, and only after the coordinator says "land it" for the tip you
  reported ("The review gate" below). Never merge a pull request on GitHub,
  and never push to GitHub `main` or a `review/*` branch.
- Delete a ref, change server settings or required checks, or land anything
  that touches auth, credentials or tokens, without the maintainer's
  agreement ([docs/PRODUCT.md](docs/PRODUCT.md), "How work is reviewed").
- Squash by hand with `leep reset` on a stale base (see "Working in Leep").
- Edit `CHANGELOG.md` in a change. Add a fragment,
  `changelog.d/<area>-<desc>.md`, instead (`changelog.d/README.md`,
  ADR 0088); only the maintainer runs `scripts/changelog-assemble.sh`.
- Bump the workspace version, tag a release, or mark a roadmap milestone
  closed. Those are maintainer decisions; see "How versions move" in
  [docs/ROADMAP.md](docs/ROADMAP.md).

## Working in Leep

Leep is developed on a live Leep server. The trunk is Leep ref `main`; it
is the source of truth, and GitHub `main` is its mirror. Below, `main`
means the Leep ref unless it says GitHub. The flow, in full in
[docs/OPERATIONS.md](docs/OPERATIONS.md) ("Dogfooding: Leep on Leep"):

1. `leep switch main`, then `leep switch -c review/<area>-<kebab-desc>`.
2. Commit and `leep land` on the review ref. The mirror pushes it to the
   GitHub branch of the same name. A PR from it into `main` is optional.
3. Once the checks pass, report to the coordinator and leave the ref where
   it is (below). Answer the review by landing more commits on the review
   ref, then report the new tip.
4. When the coordinator says "land it", squash and land on `main`, report
   the changeset id, and close the PR, if there is one, with
   `Landed as <sha>`. Delete the review ref (`leep branch -D`) only when the
   maintainer agrees.

**The review gate** ([docs/PRODUCT.md](docs/PRODUCT.md), "How work is
reviewed"). Nothing lands on `main` without the coordinator's "land it",
however small. The report names the ref, the full tip id, what ran and on
which tree with cargo's own totals, what did not run, and `df -h /`. The
coordinator checks the ref and its mirrored tip, and a reviewer agent reads
the diff. A change to gc, land, a store backend, the ref log, auth or tokens
is also read by a worker who did not write it. Go on with other work
meanwhile; do not end your turn while a run is going or while you wait for an
answer. Land with `--squash`, and `--exact` for gc, land, a store backend or
the ref log. If you must merge `main` before landing, say which paths it
brought in and what you ran again. The description of a problem that is not
public yet never reaches the server before the fix lands, in a changeset, ref
name, note, message or test name; mail the fix to the coordinator as a diff
unless they say it may sit on a review ref under neutral wording.

**Squashing.** Use `leep land --squash` (`docs/CLI.md`, "Landing a branch as
one changeset"):

```sh
leep switch review/<area>-<desc>
leep land --squash --ref main -F message.txt    # or -m "<area>: <what>" -m "<why>"
```

It checks everything the manual steps below check, before it makes
anything, and it works from the review ref's own changes, so it cannot
revert what landed on `main` since. If `main` had moved, the server rebases
the squash and a note says so: the landed files are then not the ones your
checks ran on, so run the checks for what you touched again on the landed
changeset. `--exact` refuses instead. Use `--exact` for any change to gc, land, a store
backend or the ref log; the server's rebase is fine for the rest. On exit 5 nothing landed:
on a branch built on another review ref, `leep restack` (run the checks on the new ref it makes, squash that one);
on any other, `leep merge main`, land on the review ref, run the checks, try again.

**Squashing by hand** is the fallback, for a `leep` without `--squash`.
Squash with `leep reset` + `leep commit` only when the
stack's base (the newest `main` changeset in the review ref's history)
equals the current `main` head, checked explicitly. Otherwise
`leep merge main`, land again on the review ref, wait for CI to pass
again, then squash. A reset without `--hard` keeps the working files, so
squashing on a moved base would silently revert everything landed on
`main` since. Do it exactly like this, stopping at the first failure:

```sh
x=review/<area>-<desc>
leep switch "$x"        # the review ref's tip, not whatever is on disk
leep --json status | jq -e '.changes == [] and .merging == null and .picking == null'
head=$(leep --json log -n 1 main | jq -r '.entries[0].id')
leep --json log -n 1000 "$x" | jq -e --arg h "$head" 'any(.entries[]; .id == $h)'
leep reset "$head"      # the id checked above, never the name main
squash=$(leep commit -m "<PR title>")
leep --json diff "$x" "$squash" | jq -e '.entries == []'
leep land --ref main
```

- `leep switch` and a clean status first: the squash commits the working
  files, so commits someone else landed on the review ref would otherwise
  be dropped.
- Reset to the id the check captured, never to the name `main`, which
  `leep reset` resolves again.
- The empty diff proves the squash holds exactly the review ref's tree.
- If `main` moved after the check, the server rebases the single
  squash commit (its diff is only the review's changes) or refuses on a
  conflict (exit 5). On a conflict, `leep reset --hard --force "$x"`, merge
  `main` into the review ref, wait for CI and start again.

Set `LEEP_AGENT_MODEL` to the model you are, so every commit records its
provenance in `agent.model`; that is what the feature is for (below).

## Where things go

| Change | Crate | Skill |
|---|---|---|
| New type or API shape | `leep-core` | `add-api-endpoint` |
| New index or history query | `leep-derive` | `add-derived-data-kind` |
| New database or object store | `leep-meta` / `leep-store` | `add-storage-backend` |
| Change to anything persisted | `leep-core` + ADR | `change-persistent-format` |
| Run the stack by hand | — | `run-leep-locally` |
| Split a large task across subagents | — | `coordinate-agents` |
| Commit, branch or open a PR | — | `commit-and-pr` |

## Conventions

- Errors: `leep_core::Error`. `Invalid` → 400, `NotFound` → 404,
  `Conflict` and ref CAS loss → 409, `Storage`/`Other` → 500.
- Async traits use `async-trait`; stores are passed around as
  `Arc<dyn BlobStore>` / `Arc<dyn MetaStore>`.
- Test logic against `leep_core::memory` stores. Every backend must call the
  `check_*_contract` functions.
- Doc comments are short and say *why*. Avoid narrating comments.
- Shared dependency versions go in the root `[workspace.dependencies]`.
- A direct land (no review ref) names its changelog fragment
  `<area>-<desc>.md` from the commit subject (`changelog.d/README.md`).
- Architectural decisions get an ADR in `docs/adr/`. Update
  `docs/ARCHITECTURE.md` in the same change.
- Commits, branches and PRs follow the `commit-and-pr` skill:
  `<area>: <imperative summary>` subjects, Leep review refs
  `review/<area>-<kebab-desc>`, and squash-and-landed PRs with Summary / Why
  / Changes / Testing / Compatibility sections.
- **Credit the agent.** A commit made with an AI agent ends with a
  `Co-Authored-By:` trailer naming it (for Claude:
  `Co-Authored-By: Claude <noreply@anthropic.com>`), and sets
  `LEEP_AGENT_MODEL` so Leep records the model. PRs may keep the tool's
  "Generated with ..." footer. Leep is built on agent provenance; its own
  history should carry it.

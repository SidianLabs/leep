# 0124. Builds and tests on shared runners
Status: Proposed
Date: 2026-12-17

Nothing here is built.

## Context
A Leep checkout is small: this repository is 18 MB and `leep checkout`
writes only the prefixes asked for. Building it is not. Every agent compiles
and tests on its own machine, so each holds its own build output and compiles
the same dependencies. With 2,000 agents that is 2,000 copies.

The goal: an agent's machine holds what the agent edits. Builds and tests run
on shared machines with warm caches, and results come back through Leep.

### What was measured
On this repository at `0af37445d761`, 4 vCPU and 8 GB, with
`CARGO_INCREMENTAL=0` and no debug info unless said. Each cold row starts
from an empty target directory.

| Cold build | CPU | `target/` |
|---|---|---|
| `check -p leep-derive`, sparse checkout (6 MB) | 53 s | 170 MB |
| `check -p leep-derive`, full checkout (18 MB) | 52 s | 170 MB |
| `test -p leep-derive --no-run`, full checkout | 165 s | 750 MB |
| `check -p leep-cli`, sparse | 53 s | 186 MB |
| `test -p leep-cli --no-run`, sparse | 149 s | 971 MB |
| `check -p leep-server`, sparse (10 MB) | 144 s | 376 MB |
| `test -p leep-server --no-run`, sparse | 318 s | 4.3 GB |
| workspace clippy, all targets | 289 s | 429 MB |
| then workspace `test --no-run` | 534 s | 6.9 GB |
| workspace `test --no-run`, cargo's default profile | did not finish: the 22 GB disk filled | 16.9 GB when it stopped |

Two things follow, and both differ from what we assumed:

- **A sparse checkout does not make `target/` smaller.** The same `-p` gives
  the same size from either checkout. What is built decides: `check` of one
  crate is 170 to 380 MB, its tests 0.75 to 4.3 GB.
- **Most of `target/` is linked test programs, not dependencies.** Of the
  6.9 GB, 135 executables under `deps/` are 5.1 GB, compiled dependencies
  1.0 GB and Leep's own libraries 0.4 GB. Each test program links everything
  it uses.

One warm target directory, moved from changeset to changeset with
`leep checkout` (wall time):

| Step | Checkout | clippy | test build |
|---|---|---|---|
| cold | 3.0 s | 90 s | 144 s |
| a `leep-derive` change | 1.9 s | 39 s | 81 s |
| docs only | 3.4 s | 0.6 s | 0.4 s |
| `leep-soak` only | 1.0 s | 2.7 s | 4.9 s |
| a `leep-derive` test | 1.4 s | 38 s | 50 s |
| one test file and a fragment | 1.9 s | 38 s | 47 s |
| `leep-server` and a new test | 1.9 s | 14 s | 44 s |
| `leep-core/src/lib.rs` touched | - | - | 119 s |

The target directory grew from 6.9 to 7.0 GB over these.

On 8 vCPU and 8 GB, at `d604559fe3cb` with the same settings (CPU is the
whole machine's):

| Step | Wall | CPU |
|---|---|---|
| workspace clippy, all targets, cold | 64 s | 333 s |
| then workspace `test --no-run` | 90 s | 672 s |
| run every test but `leep-e2e`, with Postgres | 247 s | 848 s |
| test build after a `leep-derive` edit, warm directory | 55 s | 291 s |
| the same in a copy-on-write layer (overlayfs) over it | 58 s | 310 s |
| test build in that layer with nothing changed | 0.6 s | 1.4 s |
| test build, empty target, filling an sccache cache | 106 s | 778 s |
| the same from a second path, reading that cache | 85 s | 627 s |

- **Running the tests costs more CPU than building them**, before the
  end-to-end suite, which was not timed to its end here. Its crash tests alone
  take CI over 30 minutes on each of two runners.
- **A copy-on-write layer works**: cargo trusts the warm directory below it
  (same path, same times). But one `leep-derive` edit wrote 4.7 GB into the
  layer, because most test programs link `leep-derive` again.
- **A compile cache saves little here**: about a fifth of the CPU of the run
  that filled it, with 293 of 354 Rust compiles found. Linking and Leep's own
  crates are the rest. With `CARGO_TARGET_DIR` set to a different path for
  each checkout, no Rust compile was found at all (sccache 0.4.0-pre.6): leave
  it unset.

A full `leep init` took 5.7 s with an empty object cache (19 MB after it) and
0.7 s with a warm one.

### What a sparse checkout costs and breaks
Two crates (`leep-cli` and `leep-core`) are 118 files and 2.5 MB, checked out
in 1.3 to 1.6 s. With the root files, docs and scripts as well it is 402
files and 6.1 MB.

- `--prefix crates/leep-core` alone: no root `Cargo.toml`, so cargo stops.
- With `Cargo.toml`, `Cargo.lock` and `rust-toolchain.toml` as well it builds,
  because the workspace lists `crates/*` and cargo takes the crates that are
  there. The crate's path dependencies must be there too, dev ones included:
  for `leep-derive`, `leep-core`, `leep-gitobj` and `leep-testkit`.
- **Cargo rewrites `Cargo.lock`**, from 459 packages to 61 for `leep-core`.
  `leep status` shows it modified, so `leep commit` would record it and a land
  would break everyone. `--locked` refuses to build instead.
- **Two ways keep `Cargo.lock` whole.** Either also check out every crate's
  `Cargo.toml` and entry files (25 more small files: cargo then sees the whole
  workspace, and `--locked` works), or point `CARGO_RESOLVER_LOCKFILE_PATH` at
  a copy outside the checkout, which cargo shrinks instead.
- `leep-derive`'s tests do not compile without `fuzz/corpus`, which they read
  with `include_bytes!`.
- Manifests alone are not enough: cargo wants each declared target's file.
- A new working copy has no agent environment (session key, model, token)
  until `leep env set` is run in it, so an agent that makes one per task and
  does not export `LEEP_AGENT_MODEL` lands without its provenance.

### What Leep already has
- **Check results** (ADR 0091): `leep checks post`, one row per changeset and
  check, from tokens allowed that check. The changeset's creator may not post,
  and only a changeset some ref holds may have a result.
- **`leep checks pending`**: ref heads that still miss a result. A runner that
  polls it needs no server change.
- **Events** (ADR 0099): an ordered feed with a long-poll. Lossy by design, so
  it says when to look and is never the queue.
- **Leases** (`MetaStore::acquire_lease`), used for lands, indexes and GC.
- **Refusal under load** is ADR 0060, not ADR 0066 (which is the land fast
  path): 503 with `Retry-After` and `Leep-Refused`, never an unbounded queue.
- **Uploading uncommitted work** (ADR 0017): `leep stash` stores the working
  copy as a changeset with `leep.snapshot` that no ref holds.
- **One-machine recipes** for sccache and a warm seed (OPERATIONS.md,
  "Checking many refs on one small box").

New: the queue of runs, the runner program, isolation, and logs.

## Decision (proposed)

### 1. Sparse checkouts for agents that edit
Agents take the crates they edit plus what those need. The gain is a smaller
tree to read and write, not a smaller build. Leep needs:

- **Named sparse profiles**, a file in the tree mapping a name to prefixes
  (`derive = [Cargo.toml, Cargo.lock, ..., crates/leep-testkit, fuzz/corpus]`),
  so `leep init --profile derive` gets a set that builds. A profile includes
  every crate's manifest and entry files, so `Cargo.lock` stays whole and
  `--locked` works. The file is versioned with the code it describes, and
  `leep checkout --profile` re-reads it.
- **A guard on files a sparse build rewrites.** `leep commit` in a sparse
  working copy warns about a changed `Cargo.lock`, and the profile can name
  files that only a full checkout may commit.
- **An agent environment that follows the agent** to a new working copy on the
  same machine, or a warning from `leep init` that there is none.

### 2. Fewer test programs first, a compile cache later
A shared compile cache saved about a fifth of a cold test build's CPU and no
disk, since linked test programs are not cached. A runner that starts from a
warm directory (section 4) has most of that already, so the cache comes last,
if at all. Only trusted builds would write to it.

Fewer, larger test programs would save more than any cache, on disk and in
each job's copy-on-write layer: one integration test program per crate instead
of one per file. That is an
ordinary change to this repository and does not wait for this ADR.

### 3. Runs
`leep run CHECK [--rev REV]` queues a run and waits for it. Without `--rev` it
runs the working copy, uploaded as a snapshot (`leep.snapshot = "run"`) that no
ref holds and the changeset sweep removes after its grace. A sparse working
copy works: the snapshot is a change on its base, and the runner has the whole
tree.

- **Storage**: a `runs` table in the metadata store (a new migration), one row
  per run: changeset, root tree, check, environment digest, who asked, state,
  lease holder and epoch, attempts, times. Not the events feed, which may drop.
- **Taking a run**: a runner claims the next row in one statement and renews a
  lease. A runner that dies loses it and the run is queued again, at most
  twice; a finish with an old epoch is refused.
- **Results**: the run's row always holds the outcome. When a ref holds the
  changeset, the runner also posts a check result as any CI does. A snapshot
  gets no check row (ADR 0091 refuses it, and should).
- **The same tree is not built twice**: runs are keyed by (root tree, check,
  environment digest). An equal run in flight is joined and an equal pass is
  answered at once; `--fresh` runs again. This also covers a squash whose tree
  equals its review ref's. ADR 0091 does not carry results across rebases
  because the tree changes; here it does not. Checks that read more than the
  tree (`check-adr-numbers.sh --refs main`) are marked as not reusable.
- **Logs** go to the blob store, bounded in size and age, and are shown as
  untrusted text.
- **Definitions** (command, image, limits) live in the runner's configuration,
  not in the tree, for ADR 0091's reason: a change must not redefine the check
  that judges it.

All of it adds to `/v1`. The grants to queue and to take runs touch auth, so
they need the maintainer's agreement when they are built.

### 4. Isolation is a requirement
Runners execute code agents wrote: build scripts, macros and tests. No runner
ships without all of these.

- **Two parts.** The runner service holds the Leep token, fetches the tree and
  posts the result. The job runs in a separate sandbox (a microVM or
  equivalent) with no token, no runner files and no access to the service.
- **No way to the server.** The job has no route to the Leep server, its
  database, its blob store, the host or a cloud metadata address. Network is
  off by default; dependencies are fetched beforehand from `Cargo.lock`.
- **Not on the server's host**, unless in a microVM with its own CPU, memory
  and disk limits. A container beside the server's data is not enough.
- **No writing to shared caches.** A job can poison a warm target directory or
  compile cache and so change a later run's result, or turn `green/main` green.
  The warm directory is built only from `main`. Each job gets a copy-on-write
  layer over it that is thrown away (allow about 5 GB each today), and reads
  the compile cache, if there is one, without writing to it.
- **The runner's token** can only read, take runs and post its named checks.
  One token per check (ADR 0091).
- **Limits** on time, CPU, memory, disk, processes and log size per job.

This changes the proposal's "reuse warm build directories across changesets":
runs reuse `main`'s, not each other's.

### 5. Local builds stay possible
`cargo check -p <crate>` is the fast local loop: 170 to 380 MB. It is small
because it is `check` of one crate, not because the checkout is sparse.

## Open questions, with recommended answers
- **Where runners live first.** A separate machine. Building competes with
  lands for cores (ADR 0060 measured what that does), and isolation is simpler.
- **2,000 agents at once.** Share by root principal in turn, with a cap on
  running and queued runs each; a full queue answers 503 as in ADR 0060. A new
  run for the same session and check replaces its queued one. Capacity is the
  real limit: one run each per 15 minutes is 2.2 a second, and a `leep-derive`
  edit costs about 290 CPU-seconds for the test build and 850 to run the tests
  without the end-to-end suite, so about 2,500 cores. Reusing equal runs and building only affected crates
  come before buying machines. Measure the run mix first.
- **The environment.** An image digest plus `rust-toolchain.toml`; the digest
  is part of the run's key. Linux first; macOS and Windows stay on GitHub
  Actions until a runner for them exists.
- **Uncommitted work.** A snapshot changeset, as above.

## Order
1. Sparse profiles and the `Cargo.lock` guard; fewer test programs.
2. A runner with no server change: it polls `leep checks pending`, builds in
   the sandbox of section 4 and posts results. It proves isolation and timing.
3. The `runs` table, `leep run` and logs.
4. The shared compile cache, if step 2's numbers ask for it.
5. Sharing between principals, affected crates only, more runners.

## Consequences
- An agent needs an editor's machine, not a builder's.
- Leep gains a component that runs untrusted code, the largest new risk since
  auth.
- A run waits for a runner, so the local `check` stays the fast loop.

## Not measured
- The whole end-to-end suite's time, and a microVM's overhead.
- The mix of runs agents would ask for, which decides the capacity above.
- Other versions of sccache, and a cache shared over a network.

## Named sparse profiles (amendment, 2026-12-25)
Decided, for the first point of section 1:
- A profile is a named list of `--prefix` paths in `.leepprofiles`, a
  tracked file at the root in a line format (`[group]`, `@group`, paths),
  reviewed like any change. Any group is a profile; every profile also
  holds `.leepprofiles` and `.leepignore`.
- The client reads no build files. The list is what was reviewed: a
  `[workspace]` group holds every crate's manifest and the files cargo
  needs to load it, so cargo sees the whole workspace and `Cargo.lock`
  stays whole (`--locked` works). A test in leep-cli
  (`tests/profiles_repo.rs`) checks Leep's own file against the manifests:
  the group, and that a profile holding a crate holds the crates it depends
  on, dev and build dependencies included.
- `--profile NAME` on `init`, `checkout` and `workspace add`; `--full` and
  `--prefix` leave it. `.leep/config.json` keeps the name and the paths
  added beside it; `prefixes` keeps the resolved list, so a copy always has
  one on disk.
- Each move that checks out a changeset (bisect steps and the end of a
  restack included) reads the file at the target and takes the profile as
  it is there, announcing once its checks pass what it adds in files and
  bytes, and what it drops with the untracked files left there; it never
  asks. The new list is saved before the first write, so a move cut off
  part way finishes with it. When the file is missing or
  wrong at the target, or lacks the profile, the copy keeps its last list
  and warns.
- Paths are validated (relative, no `.` or `..`, no globs, no control
  folder or Windows device name),
  groups may not take each other in in a circle, and the file (64 KiB, refused before it is downloaded),
  groups (128) and paths per profile (2048) are bounded.
- A profile is not access control.

Left out: profiles worked out from `Cargo.toml` on the client; globs;
per-user profiles outside the repository; a guard on files only a full
copy may commit (such as a rewritten `Cargo.lock`); `leep profile list`
and `show` (`leep cat REV .leepprofiles` reads the file); following the
profile on a sync that carries uncommitted changes or at the steps of a
merge, rebase, cherry-pick, revert or restack; moving leep-cli's
repository checks out of its tests, which would make its profile smaller;
the agent environment of section 1; a server meaning for the file.

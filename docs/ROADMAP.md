# Leep roadmap

Milestones are ordered. Each one should leave `main` releasable. Leep is first
for teams that run many coding agents against one codebase, and the order of
the milestones follows from that.

## Where things stand

Updated 2026-12-24. Update this section in the same change that ticks a box.

| Milestone | State | What stands between it and its exit |
|---|---|---|
| M1 Core loop | Closed 2026-11-02 | — |
| M2 Operable | Closed 2026-11-02 | — |
| M3 Agent-native | Closed 2026-11-02 | — |
| M4 History and search | Closed 2026-11-02 | — |
| M5 Hardening | Five "found by self-hosting" items open | Those items, then the two clean weeks: see [M5 exit](#m5-exit-the-clock) |
| M6 Operations | All but two items | Teams outside Sidian Labs running Leep for real work; published verify and GC times |
| M7 Product | Under half shipped | Multiple repositories, a second identity provider, the web view, sparse profiles |
| M8 Scale out | Not started | — |
| M9 Release candidate | Not started | — |

Leep's own development runs on a Leep server (`leep.sidian.dev`), mirrored
to GitHub. Most of what is listed under M5 and
M7 below as "found by self-hosting" came from agents using it every day.

## How versions move

Milestones are numbered M1, M2, ... and are planning labels, not versions.
The workspace version (`[workspace.package] version` in `Cargo.toml`) stays
below `0.1.0` (currently `0.0.1`) until the maintainer decides otherwise,
and nothing is tagged until then. ADRs 0007 to 0010 predate this naming and
call M1 to M3 "v0.1" to "v0.3".

- A milestone closes only when every item is done **and** its exit criteria
  hold. Ticking the last box is not enough.
- CI runs `scripts/check-version.sh`, which fails if any crate reaches
  `0.1.0`. Raising that ceiling is part of the maintainer's version change.
- Changing the version, tagging, or publishing artifacts is a
  maintainer decision. Agents never do it on their own.
- Most of the road to 1.0 is hardening, operating and using Leep for real,
  not adding features. Expect the later milestones to take longer than the
  early ones.
- `1.0` means a promise: on-disk formats, the `/v1` API and the CLI stay
  compatible, with a documented deprecation policy. That promise is only
  made once the [1.0 criteria](#10-criteria) are met.

## How this file is kept

- Tick a box in the change that finishes the item, and name the ADR, doc or
  command that shows it. A box is ticked when the work is on `main`, not when
  it is on a review ref.
- An item that is partly shipped lists its parts, each with its own box.
- New work found while using Leep goes under the milestone it blocks, in a
  "Found by self-hosting" list, with the date it was found. If it blocks
  nothing, it goes in [Later](#later--research).
- Only the maintainer writes "Closed" on a milestone.

## M1: Core loop
**Closed 2026-11-02** by the maintainer: every item done.

- [x] Core data model, storage traits, API types (`leep-core`)
- [x] Blob backends: filesystem, S3/MinIO, LRU cache (`leep-store`)
- [x] Metadata backends: SQLite, Postgres (`leep-meta`)
- [x] Derived data and operations: tree, generation, skiplist, diff, log, blame, merge, rebase, land (`leep-derive`)
- [x] HTTP server (`leep-server`)
- [x] CLI with lazy sparse checkouts (`leep-cli`)
- [x] Git import and export (`leep-git`)
- [x] End-to-end test: import a git repo, run 50 concurrent agent lands, export back to git

## M2: Operable
**Closed 2026-11-02** by the maintainer: every item done.

- [x] Token auth (static bearer tokens, read/write roles; ADR 0007)
- [x] Structured logs (`--log-format json`, one line per request)
- [x] Prometheus metrics (cache hit rates, land retries, derive latency; `--metrics-listen`)
- [x] Docker image and a docker-compose file (server + Postgres; `docs/DEPLOY.md`)
- [x] Blob garbage collection (mark from all stored changesets plus a retention window; ADR 0008)
- [x] Benchmarks: commit and land latency versus repository size (`docs/PERFORMANCE.md`)

## M3: Agent-native
**Closed 2026-11-02** by the maintainer: every item done.

- [x] Fenced two-phase blob GC that closes the last claim/delete race (ADR 0012)
- [x] Provenance: `leep log --agent`, and queries over `agent.*` metadata (`leep provenance`, `leep blame --who`)
- [x] Signed changesets (author keys; Ed25519 attestations, `--require-signatures` land policy; ADR 0010)
- [x] Review service with semantic approval rules (comment-only, whitespace-only and docs-only changes auto-approve) and per-directory owners (`OWNERS` files, `--require-review`, `leep review`; ADR 0011)
- [x] MCP server exposing Leep operations to agents (`leep-mcp`; ADR 0009)

## M4: History and search
**Closed 2026-11-02** by the maintainer: every item done, and the exit
criterion holds well past 100k changesets: all of Linux (1,484,762 commits)
derived the path-history, log-filter and search indexes without operator
action (`docs/PERFORMANCE.md`, "All of Linux" and "Path history on Linux").

- [x] Path-history index as derived data (`history-tree-v1`, `leep last-change`; ADR 0013)
- [x] Server-side code search as derived data (`leep search`; ADR 0014)

Exit: both indexes derive lazily on a 100k-changeset repository without
operator action, and their benchmarks are in `docs/PERFORMANCE.md`.

## M5: Hardening

### Everyday workflow (a git user can do a normal day's work without the API)
- [x] `leep branch`, `leep switch` and immutable tags
- [x] Rename detection in `diff` and `log --follow` (ADR 0016)
- [x] `sync` that rebases uncommitted work, and `leep stash`
  - [x] A `sync` or `land` cut off while it carries uncommitted changes is
    finished by running it again, or undone with `sync --abort`
    (ADR 0017, amendment of 2026-12-27)
  - [ ] The same for `land --squash` cut off while it moves the copy
- [x] `leep restore`, `leep amend` and `leep reset` for unlanded work
- [x] `leep merge`, `leep rebase`, `leep revert` and `leep cherry-pick` (ADR 0019)
- [x] Ref log (history of every ref move) and `leep undo` (ADR 0018)

### Hardening
- [x] Self-host Leep's own development on a Leep server, mirrored to GitHub,
  with the git bridge keeping the mirror in sync (`leep.sidian.dev`;
  "Dogfooding: Leep on Leep" in `docs/OPERATIONS.md`)
- [x] Fuzz every decoder (postcard objects, derived rows, API request bodies,
  OWNERS and policy files) and the comment lexer; run the fuzzers in CI
  (`docs/FUZZING.md`)
- [x] Crash-consistency tests: kill the server and GC at random points and
  check that no ref, changeset or blob reachable from a ref is lost (ADR 0021)
- [x] Fault injection in the storage traits: timeouts, partial writes, errors (ADR 0021)
- [x] Long-running soak test: many agents landing for hours against Postgres
  (`leep-soak`, ADR 0022; scheduled weekly in `.github/workflows/soak.yml`)
- [x] Security review of auth, signing, review policies and GC, with findings
  fixed or written down in the relevant ADR (`docs/SECURITY-REVIEW.md`)
- [x] Request size, rate and concurrency limits per token (ADR 0020)
- [x] Blame folds each other parent of a merge into it when that parent is
  replayed (ADR 0065)

### Found by self-hosting
These keep the exit clock from starting. Each one was found by the soak, the
fault sweeps or agents landing on `leep.sidian.dev`.

- [x] A land the server copied twice is not landed again (2026-12-18)
- [x] `land --squash` lands nothing when the branch is already there (2026-12-18)
- [x] A squash claim's tree is built under its parent's read scope (2026-12-19)
- [x] Land batches read unstored trees under the batch's scope (2026-12-18)
- [x] The soak bounds its final steps and gathers evidence for a missing tree (2026-12-18)
- [x] The lazy-read sweep also logs unscoped reads that the caches answer,
  which it used to miss (2026-12-19; `scripts/lazy-read-sweep.sh`)
- [x] The GC sweep writes no derived rows: it read generations through a
  path that stored them, so one bad read left a wrong generation behind
  (found 2026-12-19 by the fault sweep, seeds 57155 and 292; ADR 0059
  section 4, "The mark derives nothing"; both seeds pass on `main`)
- `leep-server verify --full` finishes inside the soak's limit (2026-12-18):
  - [x] It took 1,805 s on 13,148 changesets, now 332 s with the default
    blame budget and 509 s with every blame row recomputed, under the
    soak's 20-minute `--final-step-timeout` (`docs/PERFORMANCE.md`)
  - [x] The soak's limit follows the changeset count (2026-12-24): four
    times the expected verify (22.75 ms a changeset plus 0.377 ms for
    each 1,000 in the store), at least 10 minutes, unless
    `--final-step-timeout` is given
- [x] Every lazy tree read outside the recorded decisions runs under a
  scope: the lazy-read sweep's allow list holds only read machinery,
  recorded decisions and test helpers
  (2026-12-24; `scripts/lazy-read-sweep.sh`, ADR 0069 §5)
- GC keeps whole copy chains:
  - [x] Of every copy in a ref head's scan window, up to 64 links (ADR 0059
    root 3, amended 2026-12-18)
  - [x] Including a copy made inside the fence (2026-12-25): a land, a ref
    move, `/v1/rebase` followed by a ref move (as `leep restack` does) and
    the git import each rescue the chains a copy brings into a window
    (`a_land_racing_collect_keeps_the_chain_of_its_copy`,
    `a_ref_move_racing_collect_keeps_the_chain_of_its_target`,
    `a_restack_rescues_the_chain_of_a_copy_made_inside_the_fence`,
    `an_import_rescues_the_chains_its_ref_move_brings_in`)
- [x] A damaged row in the land's 1,024-changeset rebase window no longer
  fails every non-fast-forward land (2026-12-25): any one derived row of
  the window that does not decode is computed for the read or passed by,
  and the land lands what it lands with good rows
  (`a_land_goes_past_any_one_damaged_row`,
  `a_land_goes_past_damaged_root_tree_rows_of_the_head_and_its_parents`,
  `a_land_goes_past_any_damaged_row_in_its_window`,
  `damaged_ancestry_rows_change_no_answer_on_random_dags`). Data that
  cannot be computed again (changesets, tree nodes, objects, refs, the
  ref log, land records) still fails the land; a row that decodes to a
  wrong value is found only by `verify`; under a review policy a review
  row that cannot be read stands as a rejection naming its reviewer
  (422), unless it is a delegated reviewer whose roster row does not
  decode (ADR 0011, amendment of 2026-12-25)
- [ ] Deploy the land fixes above to `leep.sidian.dev`

### M5 exit: the clock
Exit: a full soak run and the fuzzers find nothing new for two weeks.

The two weeks start on the day the "Found by self-hosting" list above is
empty and the scheduled soak and fault sweeps pass. Last result: the
scheduled soak of 2026-12-21 (run 50799395641), the fault sweeps of
2026-12-24 (run 51539377050) and the fuzzers of 2026-12-24 (run
51568120256) passed.

## M6: Operations
- [x] Backup and restore for metadata and blobs, with a tested restore drill
  (`leep-server backup`, `restore` and `backup-verify`; the drill is
  `crates/leep-e2e/tests/backup.rs`; ADR 0026)
- [x] Upgrade path: versioned schema migrations for SQLite and Postgres, and a
  test that upgrades a populated store from every earlier tagged version
  (ADR 0023; until a release is tagged, from the pre-ref-log and un-versioned
  schemas, with a fixture added for every new migration)
- [x] Repair tools: verify reachability, re-derive or drop derived data by kind
  (`leep-server verify` and `repair`; ADR 0025)
- [x] Runbook for every alert in `docs/OPERATIONS.md` (`docs/RUNBOOKS.md`;
  `scripts/check-runbooks.sh` keeps them in step)
- [x] Config reload without restart (tokens, keys, policies; SIGHUP, ADR 0024)
- [ ] Two or three teams outside Sidian Labs running Leep for real work
- [ ] Published times for `verify --full` and GC against history length, so
  an operator can plan the maintenance window (`docs/OPERATIONS.md`)

Exit: an operator who has never seen Leep can deploy, back up, restore and
upgrade it from the docs alone.

## M7: Product

### Many agents on one codebase
- [x] Coordination: sessions, overlap notices and duplicate flags, context
  packs, notes and an event feed (ADRs 0095 to 0099, 0113, 0115;
  `leep session`, `leep who`, `leep note`, `leep watch`, `leep context`)
- [x] Review requests and an inbox that close when the change lands, is
  superseded or expires (ADRs 0086, 0087, 0110, 0121)
- Private work:
  - [x] A checkout marked private sends no write to the server
    (`leep private`; the stopgap in ADR 0130)
  - [ ] Private review refs (proposed:
    [ADR 0130](adr/0130-private-review-refs.md))
- [x] A conflict report from `leep-mcp` bounded in size: the first
  conflict always comes with its text, and further ones with theirs while
  the report stays within 128 KiB as sent; the others are named with their
  sizes (`text_left_out`, `read_sides`). At most 1,000 paths are named and
  the rest counted, and `leep_resolve_and_land` names the next paths
  without a resolution, so the resolving goes a page at a time
- [x] An index from a changeset to its reviewers
  ([ADR 0128](adr/0128-index-from-a-changeset-to-its-reviewers.md);
  `leep-server index-reviews`)
- Merges that know what a squash holds
  ([ADR 0129](adr/0129-merges-know-what-a-squash-holds.md)):
  - [x] A squash records the tip it holds (the row and the claim)
  - [x] Merges read those rows, once the server's marker is set
    (`leep-server index-squash-holds`; ADR 0129, "What is built")

### Repositories and identity
- [ ] Multiple repositories per server, each with its own refs, tokens and
  policies (design accepted, not built:
  [ADR 0054](adr/0054-multiple-repositories-per-server.md))
- Identity beyond static tokens:
  - [x] GitHub login and signed tokens (ADRs 0116, 0117)
  - [x] Agent identities as signed tokens carrying their grants (ADR 0119)
  - [ ] OIDC or mTLS
  - [ ] Per-repository roles (needs ADR 0054)
  - [ ] Leep accounts with passkeys (proposed: ADR 0118)

### Client
- [x] Shell completions (`leep completions`)
- [x] Review requests and notes addressed to you shown on every command
- [x] `leep commit -F FILE`, `leep restore --source REV PATH` and
  `leep diff FROM TO`
- [x] `leep apply` for git-format patches (docs/CLI.md, "Applying a patch")
- The `leep diff` format and the flags agents asked for:
  - [x] One documented `leep diff` format, the one git prints (docs/CLI.md,
    "The diff format"; [ADR 0142](adr/0142-diffs-print-as-git-does.md))
  - [x] `leep diff --functions` ([ADR 0143](adr/0143-diff-functions-read-rust-with-a-parser.md))
  - [x] `leep log -L` ([ADR 0144](adr/0144-history-of-a-range-of-lines.md))
- [x] Several working copies of one checkout (`leep workspace add`, `list`
  and `remove`; [ADR 0133](adr/0133-workspaces.md))
- Landing without a working copy:
  - [ ] `leep land` of a named revision, with no working copy
  - [ ] The server checks the ref ids the land expects
  - [x] After `land --squash` moves the copy to the target, a plain
    `leep land` there waits until the ref is named once (docs/CLI.md,
    "Landing a branch as one changeset")
- Clear errors:
  - [ ] A scope-check failure names where the scope came from (today it
    names the identity, the rule and its value)
  - [x] A 409 says whether resending can succeed: `retry` on its error
    body, `false` when the state it was made against has changed
    (2026-12-25)
- [ ] Named sparse profiles (`leep init --profile NAME`), so an agent checks
  out only the crates it edits and they still build (proposed:
  [ADR 0124](adr/0124-builds-and-tests-on-shared-runners.md), section 1)

### Install and integrate
- Installable releases:
  - [x] Release archives, `install.sh`, `install.ps1`, `leep upgrade` and a
    version handshake (ADR 0120; `scripts/release.sh`)
  - [ ] A release site at `/dl/v1/releases/`, public hosting and a
    published container image (proposed in `docs/RELEASING.md`; needs the
    owner's go-ahead, ADR 0120). Until then the operator serves the
    binaries (`docs/CLOUD-AGENTS.md`)
  - [ ] `cargo install`
- [ ] A read-only web view of history, diffs and reviews
- The mirror with git as the source of truth, so a team keeps GitHub's rules
  unchanged while agents land through Leep:
  - [x] Git-primary refs and two-way review branches (`--primary git`;
    ADR 0062)
  - [x] Pull requests and GitHub checks from the mirror (`--github-pulls`,
    `--github-checks`; ADR 0114)
  - [x] GitHub approvals satisfy the review gate (`--github-reviews`;
    [ADR 0063](adr/0063-github-reviews.md))
- [ ] The git wire protocol on the server, beyond derived git ids (ADR 0090)

Exit: those teams' top requests for this milestone are shipped,
and Leep's own development has run on a Leep server since M5.

## M8: Scale out
- Regional read-through cache tier
- Distributed SQL `MetaStore` backend
- FUSE virtual filesystem (`leep mount`)
- Builds and tests on shared, isolated runners, with results recorded in Leep
  (`leep run`; proposed:
  [ADR 0124](adr/0124-builds-and-tests-on-shared-runners.md))
- Published performance targets (land latency, read latency, repository
  size, and verify and GC time per changeset) with benchmarks that check them

Exit: the targets hold in a multi-region test deployment.

## M9: Release candidate
- Freeze on-disk formats and the `/v1` API; document what is stable
- Deprecation and support policy
- Complete user, operator and API reference docs
- External users running it for real work, with their feedback addressed

Exit: no format or API change needed for one full milestone.

## 1.0 criteria
- Formats, `/v1` and the CLI are covered by the compatibility promise above
- Every earlier milestone's exit criteria still hold on the release commit
- Upgrades from the last two minor versions are tested in CI
- No open security findings rated high or above
- A maintainer signs off on the release

## Later / research
- DeltaDB-style live edit streams (CRDT worktrees) between commits
- Linking each change to the agent conversation that produced it, and
  showing that conversation next to the diff in review
- Whether private content can share a content-addressed object store with
  public content (an open question for ADR 0130)

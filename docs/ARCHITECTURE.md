# Leep architecture

Leep is an open-source, server-centric version control system for
repositories where most clients are always-online AI agents and CI jobs. It
follows the design Anthropic published for its internal system Scion
("Redesigning source control at Anthropic", Oct 2026), borrows from Meta's
Mononoke (bonsai changesets, derived data) and adds Zed DeltaDB's idea of
recording agent provenance with every change.

Leep does not try to replace git for ordinary projects. It targets
repositories with very high merge rates, and interoperates with git through a
bridge: offline import and export, and a live two-way mirror that keeps a git
remote such as GitHub in step with a server ([ADR 0046](adr/0046-live-git-mirror.md)).

This document is the source of truth for how Leep fits together. Decisions and
their reasons live in [`adr/`](adr/). Wire and storage formats are specified in
[FORMATS.md](FORMATS.md). Planned work is in [ROADMAP.md](ROADMAP.md).

---

## 1. Principles

These are load-bearing. A change that breaks one needs an ADR.

1. **The server is the center.** Commit, merge, rebase, diff, blame and
   history run on the server. Clients fetch only what they read.
2. **Immutable, content-addressed data.** Blobs, trees, changesets and
   derived values never change once written. Any cache at any tier may keep
   them forever, with no invalidation.
3. **Minimal global mutable state.** Refs are the only mutable *history*
   state. They exist for `main` and release branches. Work in progress is
   identified by changeset id. A ref moves only by compare-and-swap on one
   row. Beside history there is *coordination* state (sessions: who is
   working on what before it lands): advisory, expiring rows that never
   change a land's answer, so dropping them loses no history and changes no
   ref (the land-equivalence rule, [ADR 0095](adr/0095-coordination-state.md),
   §12). Bookkeeping rows of the same kind (land records, leases, review
   requests) follow the same rule.
4. **Store the minimum, derive the rest.** A changeset lists only the paths it
   changed. Full trees, generation numbers, ancestry indexes, path history and
   blame are *derived data*, computed from parents and cached.
5. **Cost scales with the change, not the repository.** Committing rewrites
   only the directories on changed paths. Diff skips identical subtrees by
   hash.
6. **No merge queue.** Landing rebases onto the current head on the server
   and retries the CAS. Testing happens after merge and before deploy.
7. **Agent provenance is part of history.** `Changeset.extra` carries
   `agent.*` keys and is covered by the changeset hash.
8. **Thin clients.** The CLI depends only on `leep-core` and speaks HTTP. All
   repository logic lives behind the API, so it can change without client
   upgrades.

## 2. System overview

```
 agents / CI / humans
        │  leep CLI (lazy, sparse checkouts; local object cache)
        ▼
 ┌──────────────────────────┐    HTTP/JSON  (leep_core::api, v1)
 │ leep-server (stateless)  │◄──────────────────────────────────
 │  axum handlers           │
 │  └─ leep-derive::Repo    │  operations + derived data
 │      ├─ BlobStore ───────┼──► CachedBlobStore (LRU) ─► S3 / MinIO / filesystem
 │      └─ MetaStore ───────┼──► Postgres (prod) / SQLite (single node) / memory
 └──────────────────────────┘
        ▲
        │ in-process
 leep-git (import git history → changesets; export → git)

 leep-git mirror run ── HTTP/JSON (v1) ──► leep-server
        └── system git (https / ssh) ──► git remote (GitHub, GitLab, ...)
```

Any number of server instances can run behind a load balancer. They share
nothing except the two stores. Correctness depends only on (a)
content-addressing and (b) the atomicity of `MetaStore::cas_ref`.

## 3. Crates and dependency rules

| Crate | Role | May depend on |
|---|---|---|
| `leep-core` | Types, hashing, encoding, `BlobStore`/`MetaStore` traits and the `CoordStore` trait for coordination state (ADR 0095) (including listing and blob deletion for GC, a changeset id prefix lookup for short ids, listing and dropping derived rows by kind for repair, batched changeset and derived reads for history walks, derived reads of several kinds in one call, and batched derived writes and changeset-with-rows writes for changeset creation), in-memory stores, conformance tests, API types, pure rename detection, URL redaction for errors, and hiding environment values from clap help (feature `clap`) | no other leep crate; no I/O, no async runtime, except the help check behind the `test-support` feature, which only dev-dependencies enable (ADR 0131) |
| `leep-store` | `BlobStore` backends: filesystem (loose objects plus delta-compressed packs, the repack writer, and packs written by `put_many`, ADR 0029, ADR 0039, ADR 0068), `object_store` (S3/MinIO; loose objects plus the same packs, ADR 0040), `CachedBlobStore`, `open_blob_store(url)`, and the incremental blob and pack copy backup and restore use (`sync`, `packfiles`, ADR 0026, ADR 0039) | core |
| `leep-meta` | `MetaStore` backends: SQLite, Postgres (each also keeps the `CoordStore` of sessions, ADR 0095), `open_meta_store(url)`, the versioned schema migrator (`migrate`, ADR 0023), metadata snapshots and their import (`snapshot`, ADR 0026), and `analyze_meta_store`, which bulk loaders call to refresh Postgres planner statistics (ADR 0042) | core |
| `leep-derive` | `Repo`: derived data framework and kinds (including the git ids of ADR 0090, through `leep-gitobj`), plus all operations, blob garbage collection (`gc`), the delta-base walks for `repack` and the server's automatic delta repack (`pack_order`, full, loose-only or `pack_order_where`) and store verification and repair (`integrity`) | core (traits only, never a concrete backend) |
| `leep-server` | HTTP server binary `leep-server`, and its offline subcommands (`gc`, `migrate`, `verify`, `repair`, `backup`, `restore`, `backup-verify`) | core, store, meta, derive |
| `leep-cli` | Client binary `leep` | core only |
| `leep-mcp` | MCP server binary `leep-mcp` for AI agents (stdio JSON-RPC; talks to `leep-server` over HTTP) | core and the `leep-cli` library (its HTTP client); never derive, store, meta or server outside dev-dependencies |
| `leep-gitobj` | Pure git object encoding: commits and trees of changesets and tree nodes, git ids, the commit style, `changeset_for` (ADR 0090). No repository or store access | core, and gix's object encoder (`gix-object`), so its bytes are git's |
| `leep-git` | Git bridge: library plus the `leep-git` admin binary (offline `import` and `export`, which open the stores; the `mirror` daemon, which uses only the HTTP API and the system `git`) | core, derive, gitobj, and the `leep-cli` library (its HTTP client, for the mirror); store and meta only to open stores by URL in the binary |
| `leep-fuzz-targets` | Test-only (`publish = false`): fuzz harness functions and the seed corpus loader for every decoder and parser (`docs/FUZZING.md`) | core, derive, server (to drive the real router and config parsers); nothing depends on it except the `fuzz/` crate |
| `leep-testkit` | Fault-injecting `BlobStore`/`MetaStore` wrappers and a seeded fault plan, for tests (ADR 0021), and `Budget`, a wrapper of both stores that counts what a flow asks of them for the operation budget tests (ADR 0081) | core; a dev-dependency only, never a normal dependency of any crate |
| `leep-soak` | Soak test binary (`publish = false`): an agent swarm against a real `leep-server`, invariant checks, GC and restarts beside it, a trend report (ADR 0022). Starts the `leep` and `leep-server` binaries; talks to the server over HTTP only | core only (types); nothing depends on it |

Rules:
- Dependencies point toward `leep-core`. Nothing depends on `leep-server`
  except the test-only `leep-fuzz-targets`, and only `leep-mcp` and
  `leep-git` (for the mirror) depend on `leep-cli`, for its client library.
- `leep-derive` must stay backend-agnostic. It is tested against
  `leep_core::memory`.
- Every `BlobStore`/`MetaStore` backend must pass
  `leep_core::memory::check_*_contract`, also through a quiet
  `leep-testkit` wrapper.
- Not a crate rule, but a repository one: a change records its changelog
  entry as its own file, `changelog.d/<slug>.md`, never by editing
  `CHANGELOG.md`, which `scripts/changelog-assemble.sh` writes at a release
  ([ADR 0088](adr/0088-changelog-fragments.md)). Concurrent lands then
  conflict only where their code does.

## 4. Data model

| Object | Identity | Stored in |
|---|---|---|
| Blob (file bytes) | `BLAKE3(bytes)` | `BlobStore::put` |
| `TreeNode` (one directory) | `Hash::of_object("tree-v1", postcard)` | `BlobStore::put_with_hash` |
| `Changeset` | `Hash::of_object("changeset-v1", postcard)` | `MetaStore::put_changeset` |
| Ref | name → `ChangesetId` | `MetaStore`, CAS only |
| Ref log entry | `seq` → (ref, old, new, time, actor, operation, message) | `MetaStore`, appended by `cas_ref_logged` (or `cas_ref_logged_chain`, one entry per step) in the CAS's own transaction |
| Derived value | `(kind, key)` → bytes | `MetaStore::put_derived`; `put_derived_declared` for a kind the store may guard against older servers (`set_write_guard`, ADR 0128); `cas_derived` for a row a holder may overwrite after losing its lease (the GC mark manifest, ADR 0103; the derived segment manifests, ADR 0104); `cas_derived_many` for up to 256 such swaps of one kind in one round trip, each atomic on its own row (the `squash-held-v1` appends, ADR 0129). `skiplist` and `history-tree-v4` (family `changeset-v1`, ADR 0104) and `generation`, `last_merge-v1`, `root_tree` and `log-filter-v1` values (family `changeset-v2`, ADR 0105) and the code search rows and keyframes (family `content-v1`, ADR 0106) may instead be held by derived segments in the blob store |

`Changeset { parents, author, timestamp, message, changes, extra }`:
- `changes: BTreeMap<RepoPath, FileChange>` is relative to `parents[0]`. A
  root changeset is relative to the empty tree.
- `FileChange` is `Modify { content, kind, size }` or `Delete`.
- Merges have two or more parents. Changes are still relative to the first.

**Invariants.** `leep-derive` checks these on create and rejects violations
with `Error::Invalid`:
- every parent exists;
- every `Modify` blob exists, and its length equals `size`;
- `Delete` targets a file that exists in `parents[0]`'s tree;
- the resulting tree never has a path that is both a file and a directory;
- every path is at most 4096 bytes, and all paths together name at most a
  million directories (256 MiB of directory names), since building the tree
  holds each changed directory and its full path in memory.

A blob may not be the hash preimage of an object (bytes starting `leep:`
with a NUL after it): it would share a tree node's address in the
`BlobStore`, so `Repo::put_blob` refuses it with `Error::Invalid`
([ADR 0041](adr/0041-blob-and-object-address-separation.md)).

`RepoPath` is validated on construction and on deserialization, so invalid
paths cannot enter the system through any route.

**Stored changeset rows** ([ADR 0053](adr/0053-compressed-changeset-rows.md)).
The SQL backends store a changeset either as its canonical bytes or as a
zstd frame of those bytes compressed with a dictionary trained on the
store's own history (`changeset_dicts`, named by the frame's dictionary
id). The encoding lives entirely inside `leep-meta`: `MetaStore` takes and
returns `Changeset` values, readers check every decoded row against its id
as before, and ids, hashes and the API are unchanged. A server writes with
the newest dictionary it knows (it looks again on a read that names an
unknown one and at most a minute before a write), and plain rows until a
dictionary exists. `leep-server compact-changesets` trains the dictionary
and rewrites existing rows in place, beside running servers of this
version; on git/git and Linux it halves the table (about 2.9 to 1.75 GB on
all of Linux). Since ADR 0101 the server does the same by itself
(`leep_meta::auto_compact`, run by `leep_server::auto_compact` every 10
minutes, first 2 to 3 minutes after start, on a nice-19 thread with one
connection of its own, under a Postgres advisory lock so one server steps
at a time): it trains a 16 KiB dictionary from 100 changesets, 60 KiB at
1,000 and 64 KiB at 10,000, on at most 16 MiB of samples (a dictionary's
tier is read back from its size, so one over 60 KiB, such as
`compact-changesets`' default, is never replaced), stores a first one only
if the rows compressed with it plus the dictionary itself are at least 5%
smaller and a replacement only if 12% smaller, and passes over the rows not
on the newest dictionary, reading 32-byte heads and rewriting in
single-statement batches of 250 (resting three times as long as each took,
skipping rows that do not decode), until a pass has started after every
server had a minute to learn the dictionary. A frame header's claimed size is trusted for at most 1 MiB
of memory up front; larger frames decode as a stream.

**Format features** ([ADR 0055](adr/0055-store-format-features.md)). The
`store_features` table names what a store's rows use that a reader must
understand (`changeset-zstd-dict` so far). A tool records a feature before
it writes the first row that needs it (`compact-changesets` and the
automatic compaction do so before they store a dictionary). Every binary that has the table reads it on open
and refuses to start on a name it does not know, so a newer format fails
at startup rather than on the first row it cannot read. Binaries from
before the table do not check it.

## 5. Derived data

A derived kind is a pure function
`value(cs) = f(cs, value(parent₁), …, value(parentₙ))`. The framework:

1. finds ancestors without a stored value by walking parents **iteratively**
   (histories can be hundreds of thousands deep), checking and reading 256 per
   round trip and keeping only their parents, so memory follows the number of
   changesets and not their size;
2. derives them parents first, several at a time (ADR 0050, below),
   reading changesets again 256 at a time;
3. stores each with `put_derived(kind, cs_id, bytes)`; a kind may instead
   stage its rows and write a window's in one `put_derived_many`, each
   changeset's value after the rows it names (`history-tree-v4`,
   `log-filter-v1` and `last_merge-v1` do; values held back are found by
   later derivations in the same run, as a merge asks for its merge base's).

Because inputs are immutable, a value is computed at most once per kind and
changeset, and concurrent servers that race produce identical bytes.

**Parallel derivation** ([ADR 0050](adr/0050-parallel-derivation.md)). A
changeset whose parents all have their rows depends on nothing still being
computed, so `derived::wavefront` runs a missing range as a wavefront: the
range in a parents-first order with its links as positions (about 50 bytes
a changeset), a heap of ready changesets by position, and up to `jobs`
derivations at once as Tokio tasks, lowest position first (one job is the
serial order). Results return to one coordinator in the order changesets
finish, which lists parents before children; staged rows join a buffer in
that order and go to `put_derived_many` a window at a time, one write in
flight while derivation goes on, so any prefix stored is whole changesets
after their parents and a stopped run resumes cleanly. Changesets are read,
and the kind's `prepare` runs, a window ahead of the work, at most
`max(8, 4 x jobs)` windows past the oldest unfinished changeset, and within
an allowance of decoded bytes per window ahead (about 5.5 MiB, which 256
ordinary changesets fit): each read asks `MetaStore::get_changesets_within`
for what is left of it, never less than one window's allowance, and ends
where the store stopped. Tasks
inherit the derivation's held-lock list and skiplist reads. Rows are the
same bytes for any number of jobs. `Repo::with_derive_jobs` sets the number
(default: the cores, up to 8; `leep-server --derive-jobs`), and `repair
rederive --jobs` runs its recompute-compare-write per changeset the same
way.

| Kind | Value | Used by |
|---|---|---|
| `root_tree` | 32-byte tree hash. Applies `changes` to `parents[0]`'s tree, rewriting only the directories on changed paths and pruning empty ones; a row, or a value in a derived segment (ADR 0105). A row that does not decode is computed from the changeset and the first parent's tree for the read, in memory, writing no node and no row (ADR 0003, amendment of 2026-12-25) | everything |
| `generation` | `1 + max(parents)`; roots = 1; a row, or a value in a derived segment (ADR 0105). A row that does not decode is computed from the parents for the read and not written (ADR 0003, amendment of 2026-12-25) | log ordering, ancestry |
| `skiplist` | power-of-two first-parent ancestors; a row, or a value in a derived segment (ADR 0104). A row that does not decode is computed from the parents for the read and not written (ADR 0003, amendment of 2026-12-25) | `is_ancestor`, `merge_base` |
| `signature-v1` / `rebased-origin-v1` | attestations and server rebase links, keyed per (changeset, key) and per copy; not pure functions of the changeset, so written by `put_signature` and `rebase` rather than derived | signed-changeset listing and the land policy |
| `review-v1` | review verdicts, keyed per (changeset, reviewer name) (`Hash::of_object("review", id‖name)`); attestations written by `put_review`, last write wins, each with its `review-by-changeset-v1` row in the same write | review listing and the review land policy |
| `review-by-changeset-v1` / `review-by-changeset-complete-v1` | which reviewers reviewed a changeset, the rows of one changeset being neighbours (`ReviewRef`), and the marker that no review lacks its row; written by `put_review` and `leep-server index-reviews` (ADR 0128) | the review service: with the marker one range read per changeset names its reviewers, without it every possible reviewer is looked up |
| `review-source-v1` | which token posted a review for a named principal and the `source` it gave (`ReviewSource { via, source, timestamp }`), keyed as `review-v1` is; written by `put_review_source` beside the review (ADR 0063) | `source` and `via` in review listing, the audit trail |
| `delegated-reviewer-v1` | a delegated identity that posted a review here (`DelegatedReviewer { name, expires, jti }`), keyed by a hash of its name; written by `note_delegated_reviewer` when its verdict is stored, keeping the later expiry, and removed after the token expired (ADR 0119) | the review service's list of delegated reviewers whose verdicts it reads |
| `delegated-reviewer-ancestors-v1` | the ids of the tokens above a delegated reviewer's token (`DelegatedAncestors { jti, expires, ancestors }`), keyed by a hash of that token's id; written just before its `delegated-reviewer-v1` row, and removed after the token expired (ADR 0119) | the review service, so that revoking a token by id reaches verdicts held under a token below it |
| `created-by-v1` | the token that first stored a changeset (`CreatedBy { principal, timestamp }`), keyed by changeset id; written in the changeset's own store write by an authenticated `POST /v1/changesets`, never changed while the changeset is stored (ADR 0086) | `created_by` in `GET /v1/changesets/{id}`, `leep show` and review request listings |
| `squash-of-v1` | what a squash holds (`SquashOf { tip, holds }`), keyed by the squash's id; written in the squash's own store write when `POST /v1/changesets?squash_of=T` carries a claim the server checked, and for the copy a land rebases it into, never changed while the changeset is stored (ADR 0129) | `squash_of` in the create answer; merge bases (ADR 0129, second part); the review of a squash, which the branch's own reviews approve (ADR 0129, amendment of 2026-12-20); the notes of `leep merge` on a reverted squash and of `leep land --squash` on other review refs' changesets, through `/v1/merge-base?squashes=1`; the merge note's check that the branch holds the revert uses the plain merge base (amendment of 2026-12-25) |
| `squash-held-v1` | the squashes that hold a changeset (`SquashHeld { squashes }`), keyed by the held changeset's id: the reverse of `squash-of-v1`, appended by compare-and-swap before the squash is stored, for a claim and for a land's copy; an entry naming a squash whose row does not name the key is stale and skipped; kept through gc; `leep-server index-squash-holds` builds it for older rows and sets `squash-held-complete-v1` (ADR 0129, amendment of 2026-12-19) | merge bases, once the marker is set |
| `check-v1` | the newest result of one CI check on a changeset (`Check { check, outcome, by, url, summary, timestamp }`), keyed per (changeset, check name) (`Hash::of_object("check", id‖name)`); attestations written by `put_check`, last write wins, never carried across rebases, listed with one lookup per known check name (the checks policy's and every token's allow-list) (ADR 0091) | check listing, promotion of `green/<ref>`, red state and catch-up |
| `last_merge-v1` | generation of the nearest merge on the first-parent chain (0 if none); a row, or a value in a derived segment (ADR 0105) | lets `merge_base` answer from skiplists when no merge sits above the first-parent common ancestor |
| `blob-claim-v1` / `blob-condemned-v1` / `blob-rescue-v1` / `blob-doom-v1` / `blob-doom-seen-v1` | per blob hash, 8-byte big-endian unix seconds (doom adds a state byte; doom-seen is the condemnation time then when a collect first saw the doom say deleted); GC bookkeeping, not derived from changesets: claims by uploads and dedup checks, condemnation by `gc condemn`, rescue by uploads of a condemned blob, doom and doom-seen by `gc collect`, which also writes doom *deleted* where a dead run left *deleting*, for a blob that was rescued since and for one that is gone, with or without an upload of it, and prunes all four of these rows 30 days after it first saw that doom; `gc condemn` deletes claims older than its grace plus fence, which that run already ignores (ADR 0012) | blob garbage collection and the server's missing-blob checks |
| `history-tree-v4` | the changeset's history pack (ADR 0045): the nodes of a tree parallel to `root_tree` recording for each path (including deleted ones) the newest changesets that changed it, as written by this changeset's derivation, and the address of its root. A pack is cut into parts of about 16 KB; this value is part 0 and `history-node-v4` rows hold the rest. Nodes are addressed by (writer, part, index) and name changesets through a table per part, so the hundreds of nodes a merge rewrites name its few dozen ids once; nodes of more than 64 entries are stored as content-defined chunks so an edit rewrites one chunk (ADR 0027), and a changed node, chunk or chunk list is stored as a patch on an earlier whole version that names the entries it replaces by position (ADR 0037). Built from the first parent's tree plus the spines of changed paths, and at merges the paths where the second parent's history differs from the merge base's (another parent's from the first's, for octopus or unrelated merges) (ADR 0013). A row, or a value in a derived segment (ADR 0104) | path log, `last-change` |
| `log-filter-v1` | per changeset at first-parent depth `d`: for each level `j ≤ tz(d)`, the 64-bit fingerprints of the authors, `extra` keys and `agent.model`/`agent.session` values of everything reachable from it but not from its first-parent ancestor `2^j` up (side branches included); lower-cased author names by fingerprint in `log-filter-name-v1` (ADR 0047); a row, or a value in a derived segment (ADR 0105) | `log` with `author`/`extra` filters and no path |
| `blame-v3` | per (changeset, path), keyed `Hash::of_object("blame", id‖path)`: the postcard `(path, lines)` of a complete blame, following renames and merged branches (ADR 0065; the retired `blame` followed first parents only, and the retired `blame-v2` could credit a merged branch's changesets wrongly) | blame |
| `cs-condemned-v1` / `cs-rescue-v1` / `cs-doom-v1` / `gc-fence-active-v1` | per changeset id (the flag: one row), the encodings of their `blob-*-v1` counterparts; the fence of changeset GC (ADR 0059): rescues by every writer that names a condemned changeset; condemnation, doom and the flag by the sweep (ADR 0059 phase 2) | changeset garbage collection, and the rescue checks of creates, lands, ref moves, rebases, merges, attestations and mirror maps |
| `cs-tombstone-v1` | per deleted changeset id: deletion time and root tree hash, written before the delete; dropped after `--tombstone-retention` (ADR 0059 section 11) | `gc --full --backup-fence`, and the sweep's tombstone pass |
| `cs-reach-v1` | per changeset id, one byte: "a ref or ref log entry reaches it, and every parent has a row"; written parents first, plus a progress row at the zero key (ADR 0059 section 4) | the changeset sweep's incremental reachability mark |
| `gc-mark-v1` | per changeset id, tree node hash or blob hash, one byte: "referenced by a stored changeset, and everything below has a row"; written by GC marks in post-order before ADR 0103, never since; deleted by `gc --retire-mark-rows` | incremental GC marks, until the manifest says the rows are retired |
| `derived-segments-v1` | one row per family (`changeset-v1`, ADR 0104; `changeset-v2`, ADR 0105; `content-v1`, ADR 0106): the family's live derived segments in publish order, each an index blob and a data blob in the blob store with a column mask, and retired segments' blobs; replaced only by `cas_derived` under the `derived-segments` lease | the segment view every `Repo` reads the six segmented kinds through; the compactor; blob GC, which unions every family's manifest and never condemns a live segment |
| `gc-mark-segments-v1` | one row: the ordered list of live GC mark segments (blobs of sorted 32-byte hashes behind the object prefix `leep:gc-mark-segment-v1\0`), whether the `gc-mark-v1` rows still count, and retired segments; every prefix of the list is closed (ADR 0103) | incremental GC marks, which skip covered changesets and stop at marked tree nodes |
| `blob-trigrams-v2` | per blob hash: sorted trigram set of a UTF-8 text blob up to 1 MiB (delta varints), or a "not indexed" marker, stored whole (the retired `blob-trigrams-v1` encoding, which is read where a blob has no v2 row) or as a patch (codes added and removed) on the set in `blob-trigrams-keyframe-v2` of the keyframe its predecessor (the file at the same path in the directory's predecessor) is on, while `patch² <= 128 × whole`; a probe costs at most two rows. Rows of blobs no ref head has held for `--search-retention` (14 days) are deleted and derived again on demand (ADR 0014, ADR 0102). A row, or a value in a derived segment of family `content-v1` (ADR 0106) | code search |
| `blob-trigrams-keyframe-v2` | per blob hash: that blob's whole set, the base of patches; written before any patch on it, in its one encoding, so it never changes; never retired as a row (ADR 0102), and left out of derived segments once no stored patch has named it for a day (ADR 0109) | as above |
| `git-blob-v1` / `git-tree-v1` | per blob hash / tree node hash: the 20-byte sha1 git gives the blob, or the git tree of the node (a subtree with no files left out); pure functions of content (ADR 0090) | git ids of a store's objects, the coming git wire protocol |
| `git-commit-v1` | per changeset: the 20-byte sha1 of its git commit under the store's commit style, from its root tree's and its parents' git ids. Imported changesets reproduce their original commit; others carry `Leep-Changeset:` under the `trailer` style, the mirror's rule (ADR 0049, 0090). Derived on demand; deleted with its changeset by the sweep | as above |
| `git-oid-v1` | per `Hash::of_object("git-oid", sha)`: kind byte (1 blob, 2 tree, 3 commit) and the 32-byte Leep hash; written beside each forward row; a lookup checks the forward row, so one whose changeset was swept answers "unknown" (ADR 0090) | finding the Leep object a git id names |
| `git-style-v1` | one row: the store's commit style (`plain`/`trailer`, optionally `+provenance`), written once by the first derivation or mirror start (ADR 0090) | every git commit id of a changeset made in Leep |
| `tree-trigrams-v2` | per tree node hash: fixed-size bloom filter (2^19 bits) over every trigram below the directory, the OR of its children's filters, stored whole (dense or sparse), as a one-byte "saturated" marker past 2^17 bits set (admits every query; a saturated child makes its parent saturated), or as a patch (positions added and removed) on the whole filter in `tree-trigrams-keyframe-v2` of the keyframe its predecessor (the same path in the first parent's tree) is on, while `patch² <= 512 × whole`; reads cost at most two rows (ADR 0014, ADR 0094). A row, or a value in a derived segment (ADR 0106) | code search directory pruning |
| `tree-trigrams-keyframe-v2` | per tree node hash: that directory's whole filter, the base of patches; a function of content written before any patch on it, so it never changes, which the patches rely on since a `tree-trigrams-v2` row may be rewritten by a derivation from another predecessor (ADR 0094) | as above |

**Derived segments** ([ADR 0104](adr/0104-derived-segments.md)). The
values of `skiplist` and `history-tree-v4`, one per changeset and pure
functions of history, can leave the database for immutable segments in the
blob store: an index blob (sorted keys, each key's ordinal in
`(generation, id)` order, per column a presence bitmap and a block
directory) and a data blob (a table of external ids and zstd blocks of
rows), where a changeset id the value names is a backward distance to an
earlier key of the segment or an index into the external table. Values are
unchanged: a segment gives back what the row read would. One
`derived-segments-v1` row names the live segments; only `cas_derived`
replaces it. `Repo::new` wraps the metadata store in a view
(`derived_segments::view`) so every read site reads through it: the
database first, exactly as before (a row wins), then for a miss the
in-memory indexes of the live segments, newest first, reading a manifest
older than 60 s again before a miss is declared (with the miss, or in the
same `get_derived_kinds` call, so statements per operation do not change).
Those indexes are searched through one merged index per family
(`derived_segments::merged`, in memory only): the few segments published
since the last fold, then levelled runs of 16-byte entries, the newest
copy chosen by each segment's place in the manifest, so a lookup costs
about the same at 10,000 segments as at 10 and a publish about the new
segment's size, amortized (PERFORMANCE.md, "Merged segment index").
An exact count of a kind's keys in segments (`count_derived`, which
`upgrade-index` uses) is one pass over the same merged index in prefix
order, holding the keys of one prefix at a time.
A background compactor in the server (`--derived-segments off|build|retire`,
default `build`) seals rows no live segment holds once 1,024 changesets are
unsealed (or 64 after 10 quiet minutes), merges segments by tiers of four
up to 16,384 keys and 4 MiB, and in mode `retire` deletes a row equal to
its segment's value once the segment has been live for 10 minutes, after
recording the store feature `derived-segments`, the one-way door. Every
failure reads as a missing row, which derives again. Passes run on a
blocking thread: parts of one compute, or read rows, for longer the larger
the store, and one runtime worker held that long can stop every request.
`Repo::row_meta` is the store without the view: the compactor's and blob
GC's.

Segments come in **families** ([ADR 0105](adr/0105-derived-segment-families.md)),
each with its own manifest row, columns and store feature, driven by one
table (`derived_segments::codec::FAMILIES`): a column has a codec (encode,
decode, and the equality a row is compared by before it is deleted), and a
family the columns a key is expected to have before it is sealed without
waiting. `changeset-v1` holds `skiplist` and `history-tree-v4`;
`changeset-v2` holds `generation`, `last_merge-v1`, `root_tree` and
`log-filter-v1` (orders by generation, read through the view once the
generations themselves are sealed). One pass runs every family in turn
under the one lease, keeping what it carries between passes (a backfill, a
retirement, the segments it accounts for) per family; a family that fails
does not stop the others. A family added after ADR 0104 ignores a column
it does not know (never merged, never dropped), its first delete records
its own feature (`derived-segments-2` for `changeset-v2`), so binaries
that cannot read it refuse the store, and blob GC lists every manifest row
and stops at one it cannot read or of a family it does not know. The view
refreshes every family's manifest together: in the read's batch, in one
batched read, or (for a single-row read) one single-row read per family.
`cs-reach-v1` stays a row (GC bookkeeping, not a pure function).

Family `content-v1` ([ADR 0106](adr/0106-search-rows-as-derived-segments.md))
holds the code search rows and their keyframes, verbatim, keyed by blob and
tree node and numbered depth first over the heads' trees (a directory, its
files, its subdirectories; one that several directories hold counts where a
walk level by level finds it first), in blocks of 512 KiB and data
blobs of at most 1 MiB. It seals a blob or directory row only while search
row retention keeps it live (a head now or within the window; keyframes
always; superseded directory filters stay rows), leaves out at merge the
blob rows retention no longer keeps (never a directory filter; the ref log
is read again before each such merge is stored) and the keyframes no
stored patch (a sealed value or a row) has named for
`--derived-segments-expire-after` and that have no row, removes the
directory filters retention no longer keeps root first once per
`--derived-segments-expire-after` (their tree nodes' parent edges order
row deletes, parents first, then one manifest swap drops the values of
segments whose dead filters take 64 KiB and 5% of them, at most 16 MiB of
segments a round, so a stored filter still means its subtree's are at
every step; a round a moving ref ends before it stores is tried again
within the hour; with `--derived-segments off` retention deletes the rows
the same way; `off` expires no filter or keyframe), rewrites a
segment alone once a third of its bytes are dead, or once its dead bytes
stayed over 64 KiB and 5% of it for `--derived-segments-expire-after`
(a day; [ADR 0109](adr/0109-content-segments-expire-at-rest.md)), merges small
segments so their number stays near twice the family's bytes over the
cap, and compares a row with its sealed value by the set or filter they
stand for, patches resolved against their keyframes (never equal when a
keyframe is missing, unless byte-identical; a row that resolves is then
sealed again). A view read fails only for its own family's errors. Retention keeps its own lease
and touches rows only. `verify` and `repair rederive` scan the keys only a
segment holds too (`RowScan::of`), since listings stay rows.

**Unstored trees** ([ADR 0069](adr/0069-lazy-create-trees.md)). The
`root_tree` row is always stored with its changeset, but the nodes of the
tree it names need not be: a client's create builds its tree in memory and
leaves the nodes out (`--lazy-create-trees`, on by default). The rule:
a changeset's tree is either stored whole (its root node is present, and
so is every node below it) or its root is absent and the tree is its first
parent's tree with `changes` applied, that tree being stored or itself
derivable, within 64 first parents; creates keep runs to 8
(`MAX_LAZY_DEPTH`) by storing the tree of the create that would make a
longer one. Writes keep "a present root means a whole tree": a tree's root
is written after its other nodes, a tree built on an unstored base stores
the base's nodes it keeps, and a land that moves a ref to a changeset as it
is (a fast-forward, a first land) stores its tree before the move, the root
after the rest is durable, so ref heads are stored whole. `read_tree`,
`read_trees` and `read_tree_view` derive a missing node from the changeset
whose root was last looked up for it (`root_tree` and the batched readers
of `root_tree` rows record root to changeset): `derive_tree` walks first
parents iteratively to a stored (or cached) tree, rebuilds each tree up
the chain in memory with the create's code, checks each against its
`root_tree` row, and keeps the nodes in a bounded cache (a land batch
attempt also keeps every node it derived, so a slow-path merge derives the
land's tree once); reads never store them. Those maps are caches: every
read of a tree runs under the changesets whose trees it reads
(`Repo::under`, a task-local list set where a changeset is turned into its
root and per step of a history walk), and a node whose origin the caches
dropped is derived from a changeset on that list. A create builds under
its first parent, and `RootTree` derives under its first parent alone (ADR
0069 section 5). GC marks, `gc-unreachable`, `verify` and the pack order walk derived
nodes like stored ones (ADR 0069 section 4). The `gc-unreachable` report
runs on a dry-run handle (`Repo::dry_run`): the stores are read as usual,
and a `root_tree` row or node a derivation writes on the way is held in
memory and dropped with the handle, so the report, which opens the
metadata store read-only, stores nothing. The row store under the view is
held the same way, with the same rows, and a blob the store already holds
is not held again. What the report counts as reclaimable (rows, node
sizes) it reads from the stores themselves: what the handle derived was
never stored and frees nothing.

`root_tree`, `generation`, `skiplist` and `last_merge-v1` are computed
eagerly when a changeset is created and written with it in one call (ADR
0031, see "Commit" below; `last_merge-v1` from the parents' rows only, never
by deriving, and skipped when they lack one, ADR 0058).
A parent's `generation` row is checked before anything is derived from it:
where a create reads it (in the same round trip, with the rows of the
parent's own parents) and where a derived range reads the row below it,
a value that does not equal one more than its parents' is refused with an
error naming `leep-server repair rederive --kind generation`, since every
generation, skiplist and ancestry answer after it would be wrong without a
word. A parent whose generation this process already holds in its cache
is not checked at create (the value was read or computed before), nor is
one whose own parents' values are not at hand (cached or read there).
Other kinds are derived on first read (the search kinds on the first search
that needs them; see "Code search"), and every server also warms them in the
background for each ref head that moved (ADR 0028), so queries on an imported
or restarted history do not pay for the whole history. The warmer runs one
loop per index group (path history, log filter, code search), so a group
that falls behind does not hold back the others. Each loop tails the
ref log every `--warm-interval` (250 ms; `seq` is assigned in commit order, so
the tail misses nothing), lists every ref every 5 s as a backstop, and
derives all moved heads of a pass as one range per kind
(`derived::derive_heads`), so shared history is derived once and different
refs' new changesets derive side by side (ADR 0058, phase 0).
The loops run in the index lane (`leep_core::lane::Lane::Index`, ADR 0073),
and the tasks their derivations spawn keep it (`lane::inherit_index`): the
Postgres store answers them from a reserved pool
(`--meta-index-pool-size`), so queries that fill the shared pool while an
index is behind cannot slow the warmer that would catch it up.
`derive` takes a per-kind lock once a value is missing, so concurrent requests
and the warmer never derive the same range twice.
Before deriving, `derive_range` finds the missing range, keeping only each
changeset's parents. A wide frontier is walked a batch of changesets per
round trip; a frontier of at most 8 is followed a first-parent chain at a
time (`derived::chain_walk`, ADR 0077): the chain is listed down the
skiplists a level per batched read, bounded by the first row (or changeset
already found) on it, then checked and read in batches, each changeset kept
only while it is the first parent of the one above. A linear gap of N
changesets, the warmer's usual case since lands rebase, costs about
3N/256 + 2 log2(N) reads instead of 2N, and the range found is the same.

**Who builds indexes (ADR 0058).** `--indexing local` (the default) is the
above, on every server. With `--indexing lease`, each index group (path
history, log filter, code search) has a lease in the `index` scope of the
`leases` table (repository 0, the group's primary kind as name, shard 0;
`leep_derive::indexing::IndexLeases`), and only its holder warms that group;
the holder checks the lease before each staged write and stops a derivation
once it is lost, so a stale holder wastes work but never writes a wrong row.
`--indexing off` never warms. In `lease` and `off` modes queries never derive
an index while a lease lives (`indexing::bounded`): rows are parent-closed,
so a query's un-indexed part is the changesets above a set of indexed
ancestors. It finds that part (stopping at a budget) and runs on a handle
that knows it. Before walking, it counts the un-indexed first-parent chain
of its starts down the skiplists: a chain longer than the budget proves the
part over it in O(log gap) reads, so a lagging index costs a query tens of
calls instead of two round trips per changeset behind (ADR 0073). Within
the budget: the path walk examines an un-indexed changeset the way
`log_scan` does and queues its parents, then settles its queue so the page's
`next` is the indexed walk's; last-change computes the newest changes bottom
up over the part; blame walks un-indexed first-parent steps one by one
(a merged branch's down to its newest indexed first-parent ancestor);
the filtered log scans the part; search computes missing trigram rows in
memory. A request over the budget gets `Error::Indexing` (503) with
`Leep-Indexing: retry`, an answer at the newest indexed first-parent
ancestor with `stale-ok`, and without the header waits, scans more, then
gets the 503. With no live lease queries derive inline. `repair drop`,
`rederive --missing` and `upgrade-index --yes` take the leases and wait a
fence before touching rows (`ToolLease`); a drop of search kinds also takes
the search row retention's lease, whose backfill derives them too. Add new kinds with the
[`add-derived-data-kind`](../.claude/skills/add-derived-data-kind/SKILL.md)
skill. A new kind never requires a client change.

**Parents-only reads.** Walks that need only the graph read through
`MetaStore::get_parents`: the repack order, the rederive plan, the walk
that finds a derived kind's missing range, its first-parent chain walk and
the bounded reachability walk. SQLite and Postgres stream the rows, decode
and check each one whole, and keep only its parents, so a batch of wide
changesets is not held at once. Other stores answer from `get_changesets`.

**Reads within a budget.** `MetaStore::get_changesets_within(ids, budget)`
answers a prefix of `ids` in the shape of `get_changesets`, ending after the
changeset whose decoded size (`heap_size::changeset_held`) takes the total
to `budget`, so a read-ahead is bounded by what it holds. Postgres cuts on
the server by the bytes it sends, scaled by what rows have held per byte
sent so far, and returns every position up to the cut, absent ids included: the
answer's length says where the server stopped, so an id it did not reach is
never answered `None`. It reads the distinct ids and looks each up with its
own index probe (a `LATERAL` subquery; as a join it planned a scan of every
changeset). SQLite runs in the process, so it reads the whole request with
the queries of `get_changesets` and makes the same cut before decoding: a
windowed query to cut in SQL was slower. The client decodes in order, in parts side by
side when large, and stops decoding once the budget is held, so rows that
hold far more than the ratio guessed cost at most twice the budget and one
changeset per part, not the whole reply. The ratio is kept per store handle. The default
reads `get_changesets` and answers the prefix.

**Log without a path.** `log` with no path and `provenance` walk all ancestors on a heap ordered by
generation and id. The walk reads ahead in batches (ADR 0030): when it needs a
changeset it has not read, it reads up to 256 that it expects to reach next,
with their generations, root trees and skiplists, through
`MetaStore::get_changesets_within` and `get_derived_many`, issued together.
A batch's changesets are read within an allowance of decoded bytes, four
derivation windows (about 22 MiB, which 256 changesets of 400 files fit),
sized by the widths read so far; those past where the store stopped are
guessed again, and once three allowances are held unvisited the walk adds no
guesses and opens no second lane. A parent whose generation is known is not
read when its child is visited, only with the guesses near the walk or when
it pops; one whose generation is not known is read then, whatever is held.
The read-ahead reaches no further below the walk than it can hold at those
widths, less a batch's room: what it read beyond that (a second parent from
an old branch, read with its merge) is let go, and once three allowances are
held so is what lies furthest within reach, until a batch fits. A changeset
let go is guessed again once the walk is within half the distance it was
let go at and within the reach then, and is not let go again, so it is
answered at most twice (one the walk pops before it is guessed again is
read then). Many wide old branch tips merged one by one, each with a few
small changesets above its merge, are a known cost of this: a tip read
again halfway down is held until the walk gets to it, below every merge
still to come, so near the last merges the tips read again fill the limit
and the walk adds no guesses: most of its reads then answer one changeset,
the parent it asks for, until it reaches them.
Deferring those second reads made branches side by side let go and read
again many more changesets. A walk that only
goes down lets go of what it holds above where it is and drops guesses it
has passed, a walk through the ancestry cache of what it no longer needs
read, and a walk of parents guesses nothing whose parents and generation it
has kept, following those to their kept parents, a bounded number a read.
So one log holds
read ahead about three allowances, plus the answers of the two reads out
(each at most an allowance and one changeset), plus the parents it asked
for itself whose generation it did not know. While a read decodes it may hold up to twice its
allowance and one changeset per part decoded side by side, and its raw
rows: on Postgres those the server sent before its cut, about the allowance
over the store's ratio of held to sent bytes, and on SQLite every row the
batch asked for, at most 256 and as many as fit the allowance at the widths
read so far. Its
guesses are the parents of what it has read and the skiplist entries within
the batch size, so a long first-parent chain is read a window per round trip
rather than one changeset. A walk that expects to visit more than one batch
reads two at once, on separate tasks. An unfiltered log reads no further than
its limit. A long log's JSON is encoded in chunks of 512 entries on blocking
threads and streamed in order once the walk has finished, so a failed walk
still answers with an error status.
The read-ahead never changes the answer: the heap, the `seen` set and the
order are those of the plain walk, and whatever a batch did not return is read
singly at the point the plain walk would read it.
What a batch reads (parents, generations, root trees, and the generations
skiplists name) goes into the ancestry cache, and a changeset whose parents
the cache holds has them guessed at once, so a stretch this server walked or
created before is asked for in one batch of changesets alone: a repeated
`log limit=100` is one store call instead of 22 in 7 round trips (ADR 0082).
`GET /v1/log/{rev}` and `GET /v1/changesets/{rev}` also take a revision and
name the id it resolved to in `Leep-Resolved`, so the CLI asks for a ref's log
in one request; these and `/v1/resolve` report their phases and metadata reads
in `Server-Timing` (`leep_derive::read_stats`).

**Path history.** `log --path P` and `GET /v1/last-change/{id}?path=P` read
the `history-tree-v4` index instead of scanning ancestors (ADR 0013). A lookup
walks `P`'s components through the changeset's history tree, reading only the
chunk that holds each component in a large directory (and the keyframe a
patch is on), and yields the
newest changesets that changed `P` (for a directory, anything under it). The
log pushes those on a heap ordered by generation and id, yields the newest,
looks `P` up in that changeset's parents to find the next ones, and repeats. It
is iterative and returns exactly what the old scan returned, in the same order,
reading only changesets that changed the path. A merge's entry is the merge
itself if it changed the path relative to its first parent, otherwise the union
of its parents' entries, so a side branch's changes are never lost. The index
is derived oldest first, by the warmer or by the first path query, whichever
comes first.

Done alone, the walk waits for four to six reads per change, one after another.
So a plain path log that has waited for reads in its first 8 changes reads
ahead (`leep_derive::path_ahead`, ADR 0082): it cuts the first-parent chain
below with skiplists, follows the path from up to 64 cuts at once in the
request's own task, and gathers their reads into batches
(`leep_derive::batched_reads`, as blame does). The followers only prepare steps,
at most 4,096 held at a time with at most 4 MiB of changesets. The walk takes
the changes in its own order and reads a step itself where none is prepared, so
the answer does not depend on what was read ahead, nor do its errors but for one:
with a stored `generation` row that cannot be read, a log that read ahead can
have the number from a skiplist and answer in full, where a walk alone ends with
an error. It reads ahead only while the logs, blames and searches running in the
process are at most half as many as the processors (`leep_derive::read_load`).
`follow`, `last-change` and bounded queries walk alone.

`author` and
`extra` filters apply to the changesets the walk yields, so a selective filter
on a frequently changed path still reads each of them. In a plain path log
(not `follow`, which still reads each changeset to look for renames) without
a filter, the walk reads a changeset only when the ancestry cache lacks its
parents or a bounded query must examine it, and the page's changesets and
root trees are read afterwards in one batch each, so a warm path log makes
no round trip per entry.
Directory nodes keep deleted entries, so a busy directory's node grows with
every name it ever held. Nodes of more than 64 entries are therefore stored as
chunks of about 32 entries whose boundaries depend only on the names (ADR
0027): a changeset rewrites the chunk holding each changed entry and a short
chunk list, and shares the rest with its parent. A rewritten chunk would
still repeat its unchanged entries, so a changed node, chunk or list is
stored as a patch (ADR 0037): a row naming a keyframe, an earlier whole
version, and holding only the entries that differ from it. A new keyframe
starts once the patch grows past about `sqrt(128 × keyframe size)` bytes.
Patches point only at keyframes, so a row costs at most two reads, and a
lookup of a recently changed name is answered from the patch alone. Rows
depend only on the content and the first parent's stored version, so every
server derives identical bytes. Each `Repo` keeps a cache of decoded
node rows (96 MiB by default; all of `Repo`'s derive caches scale with
`leep-server --derive-cache-bytes`), so derivation does not re-read the chunks of the root and other
hot directories for every changeset. Every byte-bounded cache charges an
entry what it keeps on the heap, its map slot and `Arc` included
(`leep_derive::cache_cost`; the blob and pack caches likewise), so a limit
bounds memory rather than encoded sizes.

**Blame** ([ADR 0065](adr/0065-blame-across-renames-and-merges.md)). Blame
credits each line to the changeset that wrote it, as `git blame` does: a
changed version of the file passes each line its first parent's version
keeps (by a line diff) to that version, then each line still unexplained
that another parent's version holds unchanged to that one, parents in order,
and keeps the rest. A version whose path is new relative to its first parent
continues under the file it was renamed from there (detected as for
`log --follow`, whole files only), unless a merge took it from another
parent. The result is cached under `blame-v3` for the changeset and for the
newest changer.

The history is found by first-parent walks, described below. The walk
from the blamed changeset finds the changers on its chain; at each merge
among them that changed the file (told apart by `last_merge-v1`), every
other parent with a version different from the first parent's starts
another walk, as does the rename source of a creation. Each such walk stops
at the first changer an earlier walk found (or at a cached blame), so a
side branch costs its own changes plus a step into the main line, and the
walks together form a graph of versions. Walks start oldest first, 16 at
once, and at most 1,024 per blame; past that, or (for a bounded blame,
ADR 0058) when a branch's un-indexed steps exceed what
`--blame-scan-budget` leaves after the blamed changeset's chain, the newest
merges not yet followed keep the lines they brought in and the answer is
not cached. The complete blame at each walk's start is cached, and a walk
whose start has one is not started, so a repeated request goes further. The graph is replayed oldest first by generation, a version kept
only until the versions made from it are replayed. A version that is not
UTF-8 fails the blame when it is the blamed version, and is otherwise not
followed, by first parent, rename or merge: the version made from it is
credited as if it had no such parent, and nothing below it makes the blame
incomplete by itself (walks below it still count towards the walk limit). A blame
compares versions of at most `--blame-max-bytes` and `--blame-max-lines`:
a blamed file past them is refused unless its blame is cached, and a
version past them further down is not compared, its lines left with the
version made from it. An incomplete answer says where it stopped in
`cut` (`walk_limit` or `too_large`). A replay estimated past 16 MiB reserves its
estimate from `--blame-memory`: a detached blame waits for room, giving its
read permit back while it does, and an inline blame, a line-log page or
the warmer is refused or skips instead; the warmer asks for room from the
sizes before it reads a pair. A window's diffs run in groups
that fit what the estimate allowed, counted from the texts once read.

**Long blames** ([ADR 0078](adr/0078-blame-checkpoints-and-detached-blames.md)).
After every 256 versions replayed, the replay caches the next complete
version on the blamed changeset's first-parent line as that changer's
blame (a checkpoint, an ordinary `blame-v3` row), so a later walk stops
there and the replay starts from it. A blame runs on its own task
(`blame_flight`), one per (changeset, path, bounded), which requests for
the same blame join. It finishes and caches its answer after its request is
dropped, so a client that got 408 and sends the request again joins it or
reads the answer. The task keeps the request's `blame` permit (the
middleware puts a `ReadPermit` in the request's extensions), so detached
work still counts against the class. At most `2 × max(2, cores)` blames run
detached; past that a blame runs inline and ends with its request.

**The history of a range of lines** ([ADR 0144](adr/0144-history-of-a-range-of-lines.md)).
`GET /v1/log/{id}/lines` (`line_log.rs`) builds blame's graph of the
file's versions and goes down it newest generation first, keeping the line
spans followed at each version. Each version is diffed against its
parents' versions with blame's diff, one parent at a time (at most four),
runs of changes taken as one block: a parent the spans are unchanged in
takes them all, the parents after it are not read, and the version is not
listed; otherwise the version is an entry, shown against its first parent,
and every parent read is followed. A version reached from two children is
visited once with both children's spans. Versions over 16 MiB or
1,000,000 lines are not diffed, and an entry over 10,000 lines or 1 MiB as
sent carries numbers only. A page ends at its entry limit, 64 MiB read,
5 s or 4 MiB of text, checked before each read and before an entry is
built, after at least one version; its cursor holds the open versions, and
is checked against the graph the next request builds. Reads go through `reads::may_read`, the one check for who
may read what, which answers yes while there are no per-path read rights.

**Blames kept current** ([ADR 0083](adr/0083-keep-blames-of-tracked-files-current.md)).
Every answered blame tracks its path in memory (`blame_warm::BlameTracker`,
at most `--warm-blame-paths`, each for 30 minutes after its last blame). A
blame warmer loop (`BlameWarmer`, beside the index warmers, on the shared
connections, gated by a `blame` read permit per pass) follows each ref's
first-parent chain from where it left off and, for each landed changeset
with one parent and each tracked file it wrote, reads the cached blame of
the file's newest changer at the parent (`Repo::newest_changer_blame`: the
index's only newest changer, at or above the parent's `last_merge-v1`)
and writes the changeset's own row from it with one line diff
(`Repo::blame_extend`, the replay's `apply_base`), byte-identical to the
row a request would cache. It extends a changeset only once the
path-history index is derived at its parent and never walks: a missing
row (a merge, rename or gap broke the chain) marks the file cold on that
ref until it is blamed again. The head walk of a request looks up the
cached blame of its first changer below the tip at once and ends there on
a hit, so a blame of a tracked file at a new head is a few reads.

**Blame walks.** Each first-parent walk asks the path-history index
where the next change is. The walk
asks the path-history index where the next change is: the newest changers'
largest generation `g` says that no first-parent ancestor above `g` changed
the file, and skiplists find the lowest one at or above it. Where the
chain has no merge at or above `g` (the step's `last_merge-v1` row, read
with its index entry), every ancestor that high is on the chain, so the
changer at `g` is that ancestor and the walk goes straight to it, reading
its skiplist with its generation: on a linear history a change costs a few
reads whatever the distance to the next one. Every skiplist
read during a walk names first-parent ancestors 1, 2, 4, ... steps further
down, so the walk keeps them by generation and starts each descent from
the nearest known point, and keeps their generations, which spares a read
for changers on the chain; a step reads the index entry and the skiplist of
the changeset it moves to together. The walk reads no files itself: the
files at the examined changesets' parents, which decide whether each one
changed the file and where its history starts, are read 64 steps at a time
(root trees in one batched metadata read, each directory level of the path
in one `get_many`), and cached blames are looked up 32 changers at a time.
The head walk also reads the files and looks up the changers found so far
when it has examined 4, 12 and 28 steps, so a blame cached a version or two
back, the usual one after a land, ends the walk within a few steps; the
reference walk looks up 4, 8 and 16 changers before going to 32.

Each step needs the one before it, so a file changed thousands of times
costs thousands of round trips in a row. The first 32 steps are walked
from the tip, which is all that most files (changed rarely) and a cached
blame near the tip need. Meanwhile the first-parent chain is cut into
**stretches** of about 1/256 of the tip's generation (at least 32
generations, shorter near the tip), the cuts found a level of skiplists at
a time (each round one batched read of the lists of cuts above a gap still
too wide). If the walk goes on, the stretches below where it stopped are
walked at once, up to 64, each from its top, as separate tasks; their reads
are gathered into batched reads (`batched_reads`: single-row and batched
derived reads of any kind that arrive while a batch is out go in the next
`get_derived_kinds`, one statement on Postgres, blob batches in the next
`get_many`), so the stretches advance a step per round trip together. A stretch does not know the file
at its top, which is where the stretch above ends, so its first step's
cached blame is looked up in case it changed the file; the steps are then
taken in order, newest first, each stretch's first step judged against the
file the one above ended with, down to the first step that ends the walk
(the file's creation, the chain's root or a cached blame), and the walks
below it are dropped. A stretch whose top has no index entry for the path
lies below the file's creation and stops at once. The steps are exactly
those of one walk, so the answer is too, and a file untouched for most of
history costs a few reads per stretch rather than any per changeset.

The versions are read 64 (and at most 32 MiB) at a time, in replay order,
each window while the one before is diffed on several threads (a merge's
diffs against its other parents among them). Each diff is the one
`similar::TextDiff::diff_lines` makes, with each version split into lines
and its lines numbered once per task rather than twice per diff (Myers
compares lines only for equality, so the numbers give the same diff), and
lines carry only (changeset, line) until the last version gives them their
text. The changeset summaries are one `get_changesets`.

**Rename detection** ([ADR 0016](adr/0016-rename-detection.md)). Changesets
store a rename as a delete plus an add, and renames are detected when
displaying, with nothing persisted. `leep_core::rename` pairs the deleted and
added files of a diff: exact (same hash and kind, always, linear), then
same-bytes-with-a-mode-change, then line-multiset similarity for text files up
to 1 MiB (`2 * common / total` by bytes, threshold 50 by default, greedy by
score then path), symlinks exact only. Similarity is skipped, and reported as
`renames_truncated`, past 1000 x 1000 candidate pairs, 256 MiB or 4 million
distinct lines of candidates, or 200 million shared-line steps; the server
runs all but small detections on the blocking pool. `GET /v1/diff` returns
the pairs beside the unchanged `entries` when asked (`renames=true`), the CLI's
working-copy `diff` and `status` run the same code, and `GET /v1/log` with
`follow=true` continues a file's path log under its old name by detecting the
rename at the changeset that created the file. Blame continues the same way
(ADR 0065). `leep diff` prints a detected rename, and every other change, as
`git diff -M` prints it, so `git apply` takes the patch ([ADR
0142](adr/0142-diffs-print-as-git-does.md)); `leep status` and
`log --follow` keep their `renamed: A -> B (N%)` lines. `leep diff
--functions` names the items (functions, impl blocks, types) each changed
line falls in, read by the client with a Rust parser in
`leep_cli::source_items`; other files, and files too large or too deeply
nested to parse safely, are `unknown` ([ADR
0143](adr/0143-diff-functions-read-rust-with-a-parser.md)).

**Provenance queries.** `agent.*` keys in `extra` (see `EXTRA_AGENT_*`) are
queryable without any new data on changesets. `GET /v1/log` takes `author`
and repeated `extra=key:value` / `extra=key` filters (ANDed), `GET
/v1/provenance` counts changesets per agent model and session and per human
author, and blame responses carry a deduplicated per-changeset summary
(author, time, first message line, `agent.*` keys). The summaries are
attached on read, so the cached blame value keeps its original encoding.
Provenance scans the newest changesets (capped at 10 000, reporting
`truncated`); it is an aggregate, so it has no cursor.

**Page cursors.** `GET /v1/log`, `/v1/search` and `/v1/reflog` answer one
capped page and, when more remains, an opaque `next` cursor that the client
sends back as `after` (`leep_derive::cursor`, layout in FORMATS.md).
`GET /v1/files` and `/v1/diff` do the same when asked with `limit` (at most
10,000; without it they answer everything), with the last path as the
cursor; `tree_ops::PathQueue` walks in path order and reads only the trees a
page needs. A log
cursor carries the walk's queue: every log walk (plain, path index, `follow`,
and the `log-filter-v1` walk with its merge-side bounds) pops in descending
`(generation, id)` and queues only ancestors, so seeding a fresh walk with
the queue continues it exactly, and pages cost what one long walk costs. A
queue wider than 64 entries falls back to "restart from the tip below the
last entry", which is correct but rescans. A search cursor pins the searched
changeset and the last (path, line), and the walk skips directories and files
before it. Cursors are bound to their query by a fingerprint and validated as
untrusted input (400 on any failure). `fields=summary` returns the same log entries
as listings need them (no changed paths, the message's first line,
`agent.*` metadata), projected after the walk, so cursors and order are
shared with full pages and either shape continues the other; `leep log
--oneline` and the MCP `leep_log` tool ask for it.

**Filtered log** ([ADR 0047](adr/0047-log-filter-index.md)). A log with
`author` or `extra` filters and no path scans its first 512 changesets
plainly, longer while at least one in 150 matches (frequent values are found
there), then continues the same walk with
the `log-filter-v1` index. Each changeset stores fingerprint sets for
first-parent stretches of `2^j` steps, `j` up to its depth's trailing zero
bits, covering everything those stretches reach, side branches included.
Before expanding a changeset the walk reads its row; if a level rules out a
match it queues the first-parent ancestor at that level's far end instead of
the parents. Every remaining match is still below something queued, so the
heap yields exactly the scan's matches in the scan's order, while reading
only changesets near matches and a row per skipped stretch. An author
substring becomes the set of author fingerprints whose name (in
`log-filter-name-v1`) contains it, found from the head's widest levels; a
filter on an `extra` value outside `agent.model`/`agent.session` uses the
key's presence. A merge's level 0 holds exactly what its other parents bring
in, found by one walk of both parents' histories newest first
([ADR 0051](adr/0051-log-filter-merge-walk.md)), as `git rev-list
first..side` does, so a back-merge that brings in a release with thousands
of merges costs one walk, not a `merge_base` per inner merge. Past 200,000
changesets the walk gives up and stores a superset from the sides' own
levels, bounding every merge. The row
also names per side the first changeset on its first-parent chain that the
first parent reaches, its *stop*, and the walk
into a side ends there, leaving the rest to the first parent's walk; without
it, the walk into a branch that merges mainline back would follow the branch
to its root. Rows, skiplists and changesets are read a batch at a time for
the changesets nearest the top of the heap. The warmer derives the kind for
ref heads; otherwise the first filtered query past the plain scan does.

**Code search** ([ADR 0014](adr/0014-code-search.md)). `GET /v1/search/{rev}`
greps a revision on the server: a literal or regex (`regex` crate), optionally
case-insensitive, restricted by path prefix and glob, matched per line. The
planner turns the query into trigrams every matching file must contain
(literal trigrams, case variants, or literals extracted from the regex syntax
tree; none means a plain scan). Execution walks the tree depth first with an
explicit stack, skipping directories whose `tree-trigrams-v2` filter lacks a
required trigram and files whose `blob-trigrams-v2` set does, then fetches the
survivors (16 at a time, order preserved) and runs the matcher on blocking
threads. A directory's children's rows and surviving nodes are read in batches
when it is opened, and the subdirectories of the directory the walk is in are
opened ahead of it, four at a time. Probing a row stops decoding as soon as
the requirement is false with every value not yet read counted as present
(the requirement has no negation, so that bound only falls). Each `Repo`
keeps the encoded `tree-trigrams-v2` rows its searches read from the store,
and the keyframes their patches are on, blob keyframes included (64 MiB of
the derive cache budget by default), so the upper directories' filters,
shared by every query and every revision that did not change them, are not
read again; rows a bounded query computes are never cached, and a
row repaired by another process is seen after a restart. Output is ordered
by path then line and is identical with or without the index, which a property
test checks; the walk is lazy, so a search that has enough matches stops early.
Limits: 100 matches by default, 1000 at most, 256 MiB of blob content scanned,
`truncated` when either is hit. Only UTF-8 text blobs up to 1 MiB are searched;
others count as `files_skipped`. The index rows are derived lazily by the first
search that needs them, or by the warmer for ref heads (ADR 0028), and are
keyed by content, so a new revision derives only what it changed. Missing
rows are derived a tree level at a time (`search::index`): the missing
directories are found with a batched read per level, then derived by height
in batches of at most 4,096 rows and 16 MiB, each batch reading its files'
rows in one call, computing the missing ones side by side and writing them
with one `put_derived_many` before its filters, and each level written
before its parents, so a stored filter always has its subtree stored (which
`stale-ok` and the bounded checks rely on; retention keeps that true for
every revision a head held within its window, and older ones derive what it
removed when searched), and a gap of many lands costs a few round trips per
level. One derivation per tree root runs at a time in a
process (`Repo::search_flights`); others wait for it and then read the rows;
a bounded query's scan stores no filter and does not wait, but stores the
blob rows of the files it probes, each a pure function of its blob.
A file's row is a patch on the keyframe its predecessor's row is on, the
predecessor being the file at the same path in its directory's predecessor
(ADR 0102); the keyframe is read with the directory's rows, through the same
cache, so a probe costs at most two rows, and the patch is applied only at
the probed codes. A blob without a `blob-trigrams-v2` row falls back to the
row an older server wrote (`blob-trigrams-v1`), while any are stored.
**Retention** (ADR 0102): a pass every `--search-retention-interval` (1 h),
under a store-wide lease in the index lane, deletes the blob rows of blobs
that no ref head holds now or held within `--search-retention` (14 days,
from the ref log's moves, read `--search-retention-skew` (5 min) early for
servers' clock skew; the `content-v1` seal uses the same edge): the
blobs below those heads are walked into a
Bloom filter (a false positive only keeps a row), the kind's keys are
listed and the others deleted in batches, checking the ref log before and
after each delete and deriving again at once a deleted row that a head
which appeared meanwhile holds (a failed restore is retried first by the
next pass). Each pass first backfills: it walks the current heads' tree
nodes it has not checked, finds blobs without a row by key
(`MetaStore::derived_present`) and derives a bounded number, which repairs
a head that reused old directory filters (a branch from an old commit, a
revert, a rollback). On a server that warms the search index (in `lease` mode, one
competing for the search group) it also
derives a current head's missing directory filters, asking about every
current root each pass (a stored filter has its whole subtree stored), the
safety net for retiring filters at rest; what it remembers as checked is
forgotten daily. Rows it writes, filter derivations' included, count
against one soft budget a pass, and every write the pass makes asks its
lease. A row or filter it cannot derive is counted
(`outcome="failed"`) and warned about once a pass, and never stops the
deletes. Searches of older revisions derive the missing rows on
their first probe and store them. Keyframes and directory filters are not
retired by these passes (the derived segment pass expires them, ADR 0109;
with `--derived-segments off` retention deletes dead filters' rows root
first). `repair drop --kind blob-trigrams-v1` copies v1 rows without a v2
row into `blob-trigrams-v2` before deleting them.
`leep-server derive-search <rev>` warms any other revision ahead of time. Clients are `leep search` and the `leep_search` MCP tool.

**Verification and repair** ([ADR 0025](adr/0025-repair-tools.md)).
`leep-server verify` and `leep-server repair` run offline against the stores
(`leep_derive::integrity`) and are the answer to data damaged at rest, which
the failure model below does not cover. `verify` walks history oldest first
from the refs (or every stored changeset with `--full`), checks that every
changeset, tree node and blob a changeset names exists and hashes to its
address (`--rehash` reads blob bytes), replays the ref log against the refs,
and compares each derived row with what the code that derives it computes from
the changeset and its parents' rows. Because parents are checked first, a
damaged row is reported where it is and later rows are judged against the true
value, so one flipped bit is one finding. The recomputation runs on in-memory
shadows of the stores, so `verify` cannot write. `repair rederive` runs the
same recomputation against the real stores and writes the rows that differ
(derivation also rewrites the tree and history nodes it derives, which restores
missing ones), several changesets at a time once their parents are done
(ADR 0050); `repair rederive --missing` only derives absent rows, through
`derive`, so a stopped initial build resumes where it was; `repair drop`
deletes a kind so it derives again on demand, through
`MetaStore::delete_derived_step` ([ADR 0052](adr/0052-fast-derived-kind-drop.md)):
a kind that is a large share of the table is deleted by walking the table in
physical order, a range of pages per short transaction, so each page is read
and changed once; a small kind in key-order batches. Its dry run counts with
`count_derived`, which reads no values. `leep-server upgrade-index`
(`integrity::upgrade`) composes these for an upgrade: it compares each
current kind's count (`estimate_derived`, which on Postgres estimates a
large kind from planner statistics, counting exactly only where a decision
depends on it) and ref heads' rows with the reachable history, derives
what is missing through `derive` from the heads (rows are stored after their
parents', so that finds every gap but one a stopped drop left), and drops
retired kinds only when told no older server reads them.
Only kinds that history can regenerate are rederived or dropped; signatures,
reviews, rebase links, GC fence rows and the ref log are refused. The table of
kinds is `leep_derive::integrity::kinds`, mirrored in the ADR.

**Backup and restore** ([ADR 0026](adr/0026-backup-and-restore.md)).
`leep-server backup` takes a consistent copy of both stores while servers and
GC run. It reads the metadata first, in one read transaction
(`leep_meta::snapshot`: `REPEATABLE READ` on Postgres, a WAL read transaction
on SQLite), and writes it as a SQLite file with the normal schema, whichever
backend it came from. It then copies the blobs the backup pool lacks
(`leep_store::sync`: a merge of two ascending listings; content addressing
makes "present" mean "correct"), and finally walks every changeset of the
snapshot against the pool and seals the result in `manifest.json`. The order
is the consistency argument: a blob a stored changeset needs is never deleted
(ADR 0012), so everything the snapshot needs is in the store when the copy
looks, however GC interleaves; the walk enforces it on every run, so no lock
against GC is needed. A tree a snapshot changeset was created without (ADR
0069) may be stored during the copy, so the copy also takes every node below
a tree node it copied, which a listing running meanwhile can miss. The pool is shared by every snapshot and only grows:
since the changeset sweep (ADR 0059) can delete changesets, the source may
later delete objects an older snapshot names, so nothing deleted at the
source is deleted or hidden in the pool (packed objects included; issue
#155). `restore` takes the snapshot whose manifest records the latest
snapshot time (names are the operator's and need not sort by time), loads
blobs, then metadata in one transaction, into empty stores only, refusing a
newer schema, a damaged file, and a blob source that is empty, missing or (the
pool) short of what the snapshot found in it. It finds out whether the
destination is empty, and whether its schema fits, before it copies anything
and without migrating it or creating a schema, so a refused one is not
migrated.
The restored stores pass `verify`. Compressed changeset rows and their
dictionaries are copied byte for byte. `backup-verify` checks a backup without
restoring it. The format is in FORMATS.md; the drill and the runbook are in
OPERATIONS.md.

## 6. Request flows

**Commit** (`leep commit`):
1. The client hashes changed files and calls `POST /v1/blobs/missing`.
2. It uploads only the blobs the server lacks: to a server that lists the
   `blob-upload-batch` feature, blobs up to 1 MiB go up to 1024 (8 MiB) to a
   `POST /v1/blobs/upload` (ADR 0134), stored all or nothing and claimed as
   single uploads are; larger blobs, and every blob for an older server or
   through a proxy that refuses batches, go with `PUT /v1/blobs/{hash}`. A
   batch that times out is sent again a step down (one in flight, smaller,
   then single PUTs) rather than failing the commit.
3. It sends `POST /v1/changesets`. The server validates the changeset, derives
   its tree and returns the id.
Nothing mutable has changed yet; the changeset is just an addressable object.

A small change (files of at most 256 KiB in all) goes to a server that lists
the `submit` feature in one `POST /v1/submit` instead of steps 2 and 3, and
from `leep_commit_and_land` without step 1 and with its land
([ADR 0150](adr/0150-submit-a-small-change-in-one-request.md)). The server
runs the handlers of the upload, the create and the land in that order, so
the files are durable before the changeset and the changeset before the ref,
and every check below is the same one. A refusal says what was stored; a
client whose submit was refused on the way or lost goes on with the separate
requests, under the same land id.

Storing a changeset (ADR 0031) costs one round of reads and one write. The
server reads, concurrently and in batches, whether the parents exist, their
generations, the first parent's root tree and skiplist, and the contents'
`blob-condemned-v1` rows. It checks parents and blobs, builds the tree in
memory and, for a client's create with `--lazy-create-trees on` (the
default, ADR 0069, "Unstored trees" in §5), stores none of its nodes but
flushes the contents it names; otherwise it writes the rewritten
tree nodes (then reads their condemnation rows in one batch). It computes the
generation and skiplist with the derived kinds' own code, and stores the
changeset with its `root_tree`, `generation` and `skiplist` rows through
`MetaStore::put_changeset_with_derived`: one statement on Postgres, one
transaction on SQLite, so the changeset never appears without them. A rebase
adds its `rebased-origin-v1` link and the git importer its commit mapping to
that write. Building a skiplist needs the lists of the first-parent ancestors
1, 2, 4, ... steps up, one after another; `Repo` caches the lists it computes
and those it reads while creating changesets (never rows read by `verify` or
`repair`, which substitute recomputed rows as they go). They are computed
after the tree write, so a create makes one metadata call at a time (ADR
0067, 0079). Whatever the batched round does not supply is read or derived
singly, as before.

**Land** (`leep land`, the no-merge-queue path), group committed per ref
within each server process ([ADR 0032](adr/0032-group-commit-for-lands.md)),
with the batch's writes staged in memory ([ADR 0043](adr/0043-staged-land-batches.md)):
```
land(cs):  check name/tag/cs; enqueue on queue(target); start a leader if none; await answer

leader(target):  while queue not empty: land_batch(take ≤64 queued (--land-max-batch), those needing
                 no merge first, no land passed over more than twice, ADR 0157)
  pipelined (ADR 0072, --land-pipeline): when a batch starts storing, take the next;
    its first attempt replays onto the head that commit will leave, over its staging,
    answers and stores nothing, then: commit applied whole → go on from that head;
    else (lost swap, failed store, lease gone, a sweep under way) → drop it,
    wait for the batch ahead to end, redo the attempt from get_ref

land_batch:
loop (≤32 attempts):
  start ← get_ref(target);  head ← start;  staging ← empty
  prefetch the lands' changesets, root trees and the head's rebase links
           (stored rebase links an earlier attempt of the batch read are kept),
    whether their contents exist (one contains_many, kept for the attempt: a
    copy's contents are checked against it, not read back, ADR 0068),
    and what target's ref log recorded for the lands' land ids;
    then, on a task beside the replays, the skiplist rows the copies stacked
    on head will be built from, one batched read per level (ADR 0079; at most
    two such tasks per process; a copy waits for it before building its list)
  for each land, writing into staging and reading it back (dropped if its caller left before it was reached;
                 after 200 ms of replay the first attempt hands the lands it has not reached
                 back to the queue's front, --land-batch-replay-ms, ADR 0072):
    if its land id is recorded (or moved earlier in this batch):
                                     that land's result (400 if the id named another cs)
    elif head is None:               move to cs                   # cs's tree staged
    elif cs is an ancestor of head:  already landed                #   if unstored
    elif head is an ancestor of cs:  move to cs                   # fast-forward (ditto)
    elif head's history holds a server-made copy of cs:  already landed
    else:
      stack ← first-parent chain from cs down to where it joins head's history,
              or to an entry whose server-made copy is in it
      if the leader's write map holds the stack's base and nothing written
         since touches the stack's paths, their directories or below them:
        copy each entry onto head, oldest first, with its own changes
          (less no-op modifies), no merge                 # fast path, ADR 0066
      else:
        replay each stack entry onto head, oldest first   # 3-way per entry,
                                                           # ours read only at theirs' paths
        conflict? → Conflicts{onto: head, conflicts, clean} for this land only
                    (the whole stack squashed into one 3-way merge vs head;
                     never auto-resolved on the server; under a strict ref
                     every path both sides changed is a conflict)
      move to replayed top, and append its first-parent chain to the write map
    a move sets head; answers that precede every move are sent at once
      (a Conflicts answer first stores the merged text its clean changes
       name: GC rescue check, flush; an error is that land's answer)
  no moves → done (staging dropped)
  store staging: blobs (one put_many: one pack of ≥16 new objects on a
                 filesystem or object store, ADR 0068; GC rescue check; flush of
                 what was not packed), then changesets and rows (one atomic
                 write); an error counts as a CAS error below
  CAS(start → head) logging one entry per move (cas_ref_logged_chain)
  CAS won → every land gets its answer;  CAS lost → jittered backoff, redo batch
  CAS errored → it may have applied: the next pass re-reads the head and
                finds each land's copy, or tries again (3 errors in a row → the error)
attempts exhausted → 409 Conflict for every land left (client retries)
```
Each land's answer is the one it would get if the batch's lands ran one after
another, and the ref log reads the same way: one entry per land that moved the
ref, with its own actor, chained from the batch's starting head, written in
the same transaction as the single ref update. Batching is what removed the
cost of contention: lands on one ref in one process never race the CAS (they
were serialized by a per-ref lock before), but each paid a ref read, a commit
and a landed-copy scan as long as the number of agents ahead of it; a batch
pays the read and commit once and its scans share the rows they read, and
where the head's line has no merge the lands of a batch share one window on
it instead of walking it each (`land_window.rs`, ADR 0152).
A batch takes the waiting lands that need no merge first
([ADR 0157](adr/0157-lands-needing-no-merge-go-first.md)). These are the
lands whose base is a changeset the leader's write map holds and whose paths
the ref has not written since, and only while the ref has answered a
conflict in the last 2 seconds. Under contention on one line, a redo made on
the newest head then lands in the next batch, instead of waiting behind the
stale lands of every other client and losing again. Changes elsewhere stop
waiting behind those merges too. Among those lands, a change that recently
lost to a conflict goes before newcomers. The queue counts each change's
losses in memory (by author, agent session and paths; at most 4,096 changes,
each for 5 minutes). The order is only a hint; the replay decides each answer
as before. No land is passed over more than twice, also when a batch
that closes early hands lands back, and lands that repeat a waiting land or
that a waiting land builds on keep their place. The choice has bounds under
the queue's lock: it looks at the first 1,024 waiting lands, and it counts
the bytes it hashes against the write map, a path twice and each of its
'/'-prefixes once. A land with more than 32 changed paths, 4 KiB of path names or
32 KiB of that cost keeps arrival order, and a batch's checks stop at 2 MiB
of it. Without a recent conflict, and with no land due among those its batch
would take in arrival order, it takes them without looking at the others.
Batches overlap ([ADR 0072](adr/0072-pipelined-land-batches.md)): while
one batch stores its writes and swaps the ref (a pack fsync and a
Postgres transaction, about half of a batch's time under load), the leader
takes the next and replays it onto the head that commit will leave, its
staging layered over the committing batch's, so its copies read the
batch ahead's unstored copies, nodes, rebase links and land ids. It holds
every answer and stores nothing until that commit is known: applied whole,
it commits next from that head (its own flush suffices, the batch ahead's
objects being stored); otherwise it is dropped and redone from the ref
once the batch ahead has ended. At most one batch replays behind the one
committing, and none behind a batch that offers no move. Its
replays write into a staging layer (`land_stage.rs`: a `BlobStore` and a
`MetaStore` over the real ones that keep writes in memory and serve them back),
so a replay costs memory reads and CPU instead of a tree fsync wave and a
transaction; the batch then stores everything with one wave of blob writes and
one `put_changesets_with_derived` before the swap, in the order a lone write
keeps, so the ref never names an object that is not durable. The CAS
still coordinates separate server processes; a lost swap redoes the batch, and
jittered backoff keeps processes from colliding in lockstep. That is not
enough under load: with several servers on one ref one instance wins every
swap and the others' lands starve (`docs/PERFORMANCE.md`, "Several servers on
one ref"). With `--land-coordination on`
([ADR 0056](adr/0056-land-coordinator-per-ref.md), `land_coord.rs`) each ref
has one coordinating server, the holder of its lease in the metadata store,
to which the others forward their lands; the CAS stays the only thing
correctness rests on:
```
land_coordinated(cs, ref):  loop until answered (at most 30 s, then 409):
  route(ref):
    this server holds a lease whose view is valid (or renews now) → batch it here (as above);
      a batch that finds the lease gone before an attempt hands its lands back → route again
    another server holds a live lease → forward the client's body and token to its address;
      no answer → ask again after 500 ms, or ask the next holder once the lease changes;
      never batch it here while that lease is live
    no live lease → take it (one conditional upsert) → batch it here
    store unreadable → forward on the last lease read while it is still live;
      none known and none can be taken → batch it here, uncoordinated
    shutting down and no other live lease → 503, the client sends it again
```
A lease lives 2 s (the TTL) from its last renewal, and only then may another
server take it; a holder trusts it until the store-reported time left, less
one renew interval (500 ms), counted from when it sent that renewal. A
holder releases a lease 30 s after its last land routed or attempt started,
or 120 s while the ref has a leader running, so one long attempt keeps it
and a hung one does not. The 30 s count starts again when the leader
stops. Lease
calls use connections of their own, so a renewal never waits behind data
traffic. So do batch leaders
([ADR 0067](adr/0067-reserved-land-connections.md)): the leader runs in
the land lane (a task-local, `leep_core::lane`), and the Postgres
store answers a task in that lane from a reserved pool
(`--meta-land-pool-size`), so request handlers holding every shared
connection cannot queue the batch they all wait for. A server keeps a warm
floor of connections open in every pool from startup on (`--meta-pool-min`,
[ADR 0084](adr/0084-warm-floor-of-postgres-connections.md)): the store opens
it before the listener binds and a keeper task tops it up after sqlx
retires idle connections, so neither a fresh server's first requests nor the
first after a quiet spell wait to connect; commands that open a store
briefly keep their pools lazy. A forwarded land is
never forwarded again. The leader of a batch is a
spawned task, so a cancelled request cannot stop a batch; a land cancelled
before its batch reached it is dropped, one already replayed lands.
Replays are cheap when lands are disjoint ([ADR 0066](adr/0066-land-fast-path-and-conflict-policy.md),
`land_fast.rs`). The leader keeps, per ref and in memory only, a write map
of the ref's first-parent line it has followed: each changeset's sequence
number, the newest one that wrote each path, and the newest that wrote below
each directory, for the last 32,768 changesets. Past 2^20 paths and
directories it forgets the oldest of them until it is half full. It
describes one head and is checked against the head every batch attempt
reads; any other head starts it again from that head, so a cold map (after
a restart or a lost lease) or another server's move only sends lands the
slow way. A stack based on a changeset the map holds, and touching no path
written since (nor a file at one of its directories, nor anything below
it), is copied without a merge: each member's own changes, less modifies
that change nothing, onto the previous copy, through the same
`rebased_copy` as the slow path, whose copy for such a stack it equals to
the byte. Everything else (overlaps, bases out of the map, stacks on their
own landed copies) replays the slow way, whose merge diffs only base
against theirs and reads ours at those paths, so it costs the size of the
land rather than the ref's churn since its base. `--land-conflicts strict`
(or `--strict-land-ref`) makes the slow path answer every path both sides
changed as a conflict instead of merging it; the default `merge` keeps the
three-way merge. A batch builds its copies' trees on the decoded nodes the
copies before them wrote, held in the attempt's staging, rewriting only
touched directories, and still stores each copy's tree and `root_tree` row.
The land policy runs on every land before any of this, and the landed-copy
scan stays for keyed lands too: a keyed land answered "already landed" from
the scan records nothing to answer its retry from.
The copy test makes `land` idempotent: a client that never saw the answer to
a land that applied (a timeout, a killed server, an error after commit) can
send it again and gets the copy back instead of a second one. It looks for a
rebased copy that `Repo::rebase` recorded (`rebased-origin-v1`), not for the
forgeable `leep.rebased_from` extra, among the head's ancestors above `cs`'s
generation, and gives up after 1024 changesets (ADR 0021). A row in that
window that does not decode is judged by its copy's `leep.rebased_from`:
a land whose changeset, stack member, or a chain of either it leads to is
refused (400, naming the row and `leep-server repair rebased-origin`),
since skipping the row could land it twice. With no claim to read, or a
chain followed to `MAX_REBASE_CHAIN` links without an answer, the copy is
compared with the changeset landing by author, timestamp and message,
which a copy keeps, and a match is refused. Any other land goes on, and
the row is logged and counted (`leep_land_damaged_origin_rows_total`)
once per server. A land or a batch reads each such row, its changeset and
its chain once. The claim only refuses: a row exists only for a server
copy, whose claim the server wrote, so a client's claim blocks nothing.
Readers whose answer can go on without the row go past it, noted in the
same count: closing review requests (the copy still counts as one, by
its own `leep.rebased_from`) and the context pack's history, whose
creator chain ends there. The review judgement never does: an origin it
cannot read may hold a rejection.
A read that fails in the store fails the land. Past that window
only a land id recognises the retry
([ADR 0057](adr/0057-land-ids.md)): a client that names its land
(`land_id`, random, the same on every retry) has the id stored in the ref
log entry of the move, in the same transaction, and a later land with that
id is answered from the entry at any age. `leep land` and the MCP server
send one (the MCP server derives it from the agent's `request_id`, the ref,
the author and the agent session when there is one, so a retry from a restarted MCP process is answered
too; docs/MCP.md); the scan stays for clients that do not.
A land onto a ref that does not exist creates it, unless the request says
`create: false` ([ADR 0036](adr/0036-explicit-ref-creation-on-land.md)), which
`leep land` does unless given `--create` (or landing the first changeset onto
`main` of an empty repository); then the step that finds no head answers 404
and the ref stays absent. The check uses the head the batch read for its CAS.
Replaying the whole stack matters: rebasing only `cs` would silently drop the
changes of unlanded changesets below it. Where the stack joins the head's
history is decided with one walk per attempt (`land_stack`). After the first
parent's cheap checks (the head itself, generations, the head's first-parent
chain), one walk of the head's history only (`ancestry::Ancestors`) is kept
for the whole stack: members are asked newest first, at falling
generations, so each continues it down to its parent's generation and no
further, instead of an ancestry search per member that walked the head's
history down to each. A member's parent's generation is its own less one,
so it is not read. The land's deadline is checked inside the walk. The stack also stops at an entry
whose rebased copy already landed: an agent that landed `a` (landed as `a'`)
and built `b` on its own `a` lands only `b`, instead of a second, empty copy
of `a`, or a false conflict when the ref changed `a`'s files since. The slow
replay skips a member that is the server's own copy of a changeset already
in the head's history (git's "already upstream"), so `leep rebase main` of a
branch whose changes landed on it lands only what the branch lacked, each as
its own copy; when every member is skipped the land answers the head. A
member that still changes files is skipped only when its own parent does
not hold the change: its origin, what that was copied from (the origin's
rows, followed to the first original, at most `MAX_REBASE_CHAIN` changesets
in all; a longer or
damaged chain replays), or a server copy of any of them
(`land_parent_scan`). One walk from the parent answers for the whole
chain. Every server copy keeps its original's author, timestamp and
message, so the walk compares each changeset it reads with the origin's
three rather than following rows, which a middle copy swept with its row,
or a copy made before the rows, would cut short; one only alike replays
the member, the safe side. Each is read once per land, the members not at
all. A changeset of the chain it meets is the change, whatever else
holds; past that check, it does not go below where the first-parent chains
of the stack's base and the first original meet, nor into a merge's other
parent that lies on the first original's first-parent chain: those are
that original's proper ancestors, and no changeset of the chain nor a copy
of one can be among them, since each copy's id hashes its origin's. When
the chain's last link names a changeset not stored, or one claiming an
origin without the server's row (the origin too), the chain may go on to
changesets whose history is unknown, an original that is the origin's own
ancestor even, and the walk has no stop. The meeting
point is found by skiplist jumps, once per member, from the base, so a
stack is not stepped down again for each member. Everything else the
walk meets is read, whatever its generation, up to `LANDED_COPY_SCAN`
changesets; a walk cut
short replays the member, and where the head still has the change, the
replay lands an empty changeset with the member's message. The head's
side stops at the origin's generation instead, where a miss only
replays. A squash (ADR 0129) holds its tip's changesets outside its
history: once the walk has found nothing, it reads the `squash-of-v1` and
`squash-looks-v1` rows of what it walked, one batched read of both kinds
per 256 changesets not read before in the land, and of the changesets they
name, to any depth, and compares those as above, a held changeset's look
taken from the looks row, so one swept after its review ref was deleted is
still compared ([ADR 0138](adr/0138-squashes-store-the-looks-of-what-they-hold.md)).
A `squash-of-v1` row that does not decode, a named changeset neither
stored nor in a looks row (a squash made before ADR 0138), or more than
`HELD_SCAN` held changesets, replays the member. A squash stored without a row (an older server's) is an ordinary
changeset to the walk. A copy made onto a parent that had the change is the change
applied again on purpose, a cherry-pick after a revert (of the original or
of the ref's own copy of it), and lands or conflicts. A copy onto a parent that lacked it is
skipped even when the head has reverted the origin since, as git skips it;
the server cannot tell it from `leep rebase main` bringing along someone
else's change that the head reverted. A member that changes nothing and
whose origin is in the head only as a server copy (an older client's sync
replayed a commit that had already landed, and its next land sends the
empty copy) is skipped too; one that changes files never is on the
strength of its origin alone. An origin the changeset sweep deleted
(ADR 0059) is in no head's history: a copy of it that changes files
replays, and an empty one is looked for by rows alone, up to
`LANDED_COPY_SCAN` changesets with no generation to stop at, and replays
when none is found; any other changeset or row missing still fails the
land. A stack holding such an empty copy skips the
fast path, which would copy it. An empty cherry-pick of a change the head
already has is skipped the same way, which loses nothing. When a
member clashes with the head on its own but the stack merges as a whole, the
land lands an empty copy of `cs` if the head already has everything the stack
ends with, and otherwise answers the stack's change as a conflict with no
conflicting path: one copy of `cs` would carry every member's change (other
authors' too, for a stack rebased locally onto another ref) under `cs`'s
message. When the replay skips members, that whole-stack answer (and the
strict pre-check, and the empty-copy case, which read it) leaves their
changes out (`land_split`): the stack's side is rebuilt from the fork,
merging in each member that lands with its own three-way merge and none
that is skipped, and only then merged against the head. A path where a
landing member's merge onto that side conflicts (it edits what a skipped
member wrote), or one above, below or at such a path, cannot be split
(taken again until none is new: a file above such a path relates every
path under the file): it is never in `clean` and is a conflict once,
between the head's file and the stack's own, which still holds the
skipped change (marked, so taking the stack's side brings it back, only
where the head reverted or changed those lines since), with every
differing region marked (`merged_with_markers` is
`None` where one side has no file, a link or no text; the client then
blocks `leep commit` until `leep resolve`). The head already holding the
stack's file there is no conflict. So a path that was clean before (the
skipped member's change brought back under the answer) can now be a
conflict. The rebuild is read only for an answer of conflicts, never for a
stack that replays cleanly; it costs one tree merge per landing member,
under the same merge limits and deadline as the replay. On conflict the client applies
`clean` (every blob it names is stored before the answer, even when the batch
moves nothing; `/v1/ready` lists `land-clean-blobs`), resolves `conflicts` on top of `onto`, commits once and lands again,
which is then a fast-forward. Stacks containing merges are rejected, and so
are stacks longer than `MAX_LAND_STACK` (1,024, the landed-copy scan): 400,
"land it in pieces". A replay runs on the ref's leader ahead of every land
queued behind it, so it checks a deadline at every stack entry: past
`REPLAY_BUDGET` (half of `MAX_BATCH_LIFETIME`) from its batch's start, that
land alone answers the retryable past-deadline 409, and the lands replayed
before it still commit.
Built ([ADR 0060](adr/0060-land-admission-and-read-limits.md), section 2):
the server that batches a ref's lands bounds its queue: by default in
seconds (`--land-queue-seconds`, 15 s, `Repo::with_land_queue_seconds`,
ADR 0068, ADR 0156), turned into batches at the ref's moving batch time (the
interval between batch ends, with batches pipelined) and never fewer than 2, and
refusing nothing before the ref's first batch ended, when there is no batch
time yet (ADR 0072); or in batches (`--land-queue-batches N`, which replaces the
seconds when given, `Repo::with_land_queue_batches`); or `off`.
`land_enqueue` checks the in-memory `RefQueue` after the name checks and
before `get_changeset`: a land that would wait behind more than `N`
batches, its own included (the waiting lands over `--land-max-batch`,
rounded up, plus one while a batch is in flight, or two pipelined ones), gets `Error::Refused`, which the server answers 503
`unavailable` with `Retry-After` (batches ahead times the ref's moving
average batch time, 1 to 30 s, half of a batch's 60 s lifetime, since ADR
0066, and later for the lands refused after others: `Returns` counts how many
are told to come back in each second, ADR 0156) and `Leep-Refused:
admission`. An unkeyed
refusal reads nothing; a keyed land first reads its id with one
`find_lands` and, if recorded, gets that answer instead. An admitted land
holds a place in the queue while it reads its changeset, so concurrent
arrivals cannot all pass the check. Queued lands are never dropped; lands a
lost lease reroutes go through the new leader's admission. Forwarded lands
count against the leader's bound, and the follower relays the refusal with
its headers, except after a forward of the same land that got no answer:
then the land may be in, and the refusal goes out as `Error::Unanswered`,
without `Leep-Refused`. A land sent with a `human` token may wait behind
`PRIORITY_HEADROOM` (1) batch more than the bound, so a person still lands
while agents keep the queue full: the server sets it per request through
`leep_derive::land_priority::scope`, `RefUpdateContext::priority` carries it
to `admit`, and a forwarded land gets it again from the client's token on
the leader. The header, not the status, tells clients that nothing was
done, so `leep land` resends even an unkeyed land after it, with jitter.
`POST /v1/land/check` runs one land's step onto the current head in a
staging layer that is never flushed, outside the queue and the lease, to
answer whether it would land: `Repo::land_check` runs `land_one`, the code
each land of a batch runs, on a dry-run handle, and stores nothing. It is
the `land_check` read class, and may carry the unstored squash of `leep
land --squash --check`. Asked with `conflicts_first`, a check whose land
is refused for review, whose first blocker waits for an approval, still replays it,
and answers its conflicts, if any, with the refusal beside them, so one
round fixes both ([ADR 0060](adr/0060-land-admission-and-read-limits.md),
amendment of 2026-12-27); a land never does.

**Branches and tags** ([ADR 0015](adr/0015-branches-and-tags.md)). Refs are
branches, except those under `tags/`, which are tags. `cas_ref_checked` and
`land` in `leep-derive` apply the rules for every caller: valid names
(`leep_core::refname`), tags are created or deleted but never moved, `land`
refuses `tags/`, and a ref a land policy covers cannot be deleted and only
moves forward (a swap to a value that does not descend from the current one
is a 422, `not_forward`). `--protect-ref` covers a ref with a policy that checks nothing
else (`ProtectOnly` in `leep-server`), for protection without signatures or
review. The CLI has no special server API for this: `leep branch`,
`leep switch` and `leep tag` are compare-and-swap calls on `/v1/refs/{name}`. `branch -d` deletes only if
`merge_base(head, target) == head`, reading the head once and passing it as
`expected` so a concurrent move fails with 409. `leep switch` refuses an
uncommitted change only on a path it writes or removes and keeps the others,
sets `target_ref` in `.leep/config.json` and materializes the branch head the
way `sync` does.

**Working copy** ([ADR 0017](adr/0017-working-copy-workflow.md)).
`.leep/state.json` records the base, the files as materialized (content, kind,
size, mtime) so `status` rehashes only files whose size or mtime changed, the
paths where conflict markers were written, and the local stash list. As git does
with "racily clean" index entries, saving the state first stamps
`.leep/clock` to read the filesystem's own "now" and records any file whose
mtime is not older than it with mtime `i64::MIN`, so the next `status`
rehashes it: a same-size edit in the same timestamp tick (a jiffy on ext4,
seconds on some filesystems) would otherwise leave size and mtime unchanged
and go unseen. The marks go into the state in memory as well, so a later
save in the same command (`land` saves after the checkout it runs, and
again after writing conflict markers) keeps them instead of writing the
real mtimes back, and a scan in the same process rehashes too. Entries
whose bytes on disk are not known to match (`reset --soft`, files `land`
and `sync` rewrite after recording them) get the same mark
(`FileState::unverified`), never mtime 0, which a real file can have.
Commands that write the working copy hold `.leep/lock` exclusive from
before they read the state to their exit, and `status` and `diff` hold it
shared (`wc_lock.rs`, [ADR 0132](adr/0132-working-copy-lock.md)); it is
taken before the cache lock, and `leep cache prune` never takes it.
`leep workspace add` makes more working copies from one, linked by
`.leep/workspace.json` (in the new one, naming the origin) and
`.leep/workspaces.json` (in the origin, listing them); `remove` deletes only
a folder linked both ways ([ADR 0133](adr/0133-workspaces.md)).
`--server` and `LEEP_SERVER` are read apart: in a working copy whose
recorded server `LEEP_SERVER` does not name (`server_match.rs`), a command
that writes refuses before its first request and a read warns once; only
`leep config server URL` moves a working copy to a new address
([ADR 0136](adr/0136-leep-server-against-the-working-copy.md), Proposed).
The commands that also work outside a working copy (`log`, `refs`, `undo`
and the like) go to the server alone only where no `.leep` is found; in a
working copy that cannot be read (or whose `.leep` is not a folder) they,
and the commands that would take a default from it, fail with its error
and send nothing, even with `--server` (`depends_on_working_copy` in
`cli.rs`); the rest of the session group goes on without its extras,
with one warning.
Credentials go only to the server they belong to (`credentials.rs`):
`LEEP_TOKEN` and `LEEP_EXTRA_HEADERS` to the one `LEEP_SERVER` names, else
the working copy's; the working copy's token to its server; the agent
token to the server recorded with it; `--token` anywhere. What is held
back is said once per command, and named again on a 401
([ADR 0139](adr/0139-credentials-go-to-their-own-server.md), Proposed).
`leep sync` and `leep rebase` replay local commits with `POST /v1/rebase`
(`overlay::move_stack`), and first ask `POST /v1/landed-copies` which of
them the target already holds as server copies, found as a land finds them
(`Repo::landed_copies`); those, and any whose replay comes out empty, are
left out, so a commit that landed while the working copy stayed on it is
not sent again ([ADR 0135](adr/0135-sync-skips-landed-commits.md)).
A land's answer says whether it moved the ref and which members of its
stack it left out, with the changeset behind each (`LandAnswer.moved`,
`skipped`): the replay records each skip `copy_of_landed` decides, per
batch attempt, and the server copies them from the land's facts.
`leep land` prints that answer: it names exactly the members `skipped`
lists (`skipped_land.rs`), says nothing new landed only when `moved` is
false, and for evidence the ref may have reverted since looks the revert
up with `landed::reverts_of`, which follows a chain of reverts so a
revert reverted since is not named, and says how far it looked.
`WorkCopy::save_state` is the only writer of `state.json`. Uncommitted
work is whatever differs from that record. A move to another changeset
builds the target's files from that record and one `GET /v1/diff` from the
base, and uses them only if their root tree, hashed by the client
(`tree_hash.rs`), is the target's `root_tree`; anything else, and every
sparse checkout, lists the target's files as before
([ADR 0137](adr/0137-moves-list-by-a-proven-diff.md)). A copy that
follows a profile in `.leepprofiles` (`profiles.rs`) works its prefixes out
again from the target's file before such a move (ADR 0124, "Named sparse
profiles"). A plain checkout (`materialize.rs`)
fetches every blob before its first write and names its target in
`materializing` until the base is recorded, with the command it is part of
in `materializing_for`, so a run cut off part-way blocks `commit` and the
commands that need a clean copy until it is run again (`status` lists the
changes below a note). A cut-off `switch` is finished by `switch REF` again,
and by `checkout <id>`, `sync` or `land`, which then also move the copy to
the switch's ref. Finishing leaves an edit made since to a file the move
does not change as it is, and refuses one to a file it does change. `sync` with local changes and
`stash` store the work as a *snapshot changeset* (parent = base,
`extra["leep.snapshot"]` = `sync` or `stash`, no ref). `sync` and `stash apply`
call `POST /v1/rebase` for the snapshot onto the new base and write the result
back as uncommitted changes (`overlay.rs`): everything is fetched first, each
file is written through a temp file and renamed, writes are journalled and
undone if anything fails, and the state is saved last. Conflicts become marker
files like in `land`, and `commit` and `land` refuse while any remain. The CLI
relabels the server's `<<<<<<< ours` / `>>>>>>> theirs` by role before writing
(`main (landed)` / `yours` for `land` and `sync`, `yours` / `ID (merging)` for
`merge`; `markers.rs`), drops an empty diff3 base section and labels a
non-empty one `||||||| base`; detection checks the `<<<<<<< `, `||||||| ` and
`>>>>>>> ` prefixes (not `=======`, a Markdown heading underline), so old and
new labels and half-deleted conflicts all count. A conflicted `land` is
remembered in `state.resolving` until a land lands or a checkout moves away,
and the commit made on the head it rebased onto records the replaced stack in
`leep.rebased_from` (comma-joined ids), a hint a server may use to carry
review verdicts over to identical changes, or to the server's own rebase of
them (ADR 0089).
Before a command discards uncommitted content (a restore, an abort, a forced
checkout), it keeps a copy in `.leep/saved/<N>/` (`saved.rs`): numbered files
and a manifest, written in a temporary folder, synced and renamed into place
before the command's first write, private to the working copy and never sent
anywhere; `leep saved` lists, restores and deletes them
([ADR 0146](adr/0146-keep-a-copy-of-discarded-work.md)). An abort keeps, and
calls discarded, only what the user wrote after the operation: a path holding
just what the operation recorded writing there is put back without a copy.
In a sparse working copy, a merge, pick or land resolution that stops on a
conflict leaves its clean changes outside the prefixes off disk; the commit
that ends it asks the server for them again by the recorded ids and adds
them (`outside.rs`, [ADR 0145](adr/0145-sparse-merges-carry-changes-outside.md)).
Untracked files outside a sparse copy's prefixes are never committed;
`status` lists them and `commit` counts them, from one bounded walk
(`status::untracked_outside`) under the root ignore files, read from the
base when they are not on disk.
Conflicts with no text merge (binary, delete versus modify) keep the local
version and are recorded in `state.unresolved`; they block the same way until
`leep resolve PATH` or `leep restore PATH` clears them. The tree merge
matches files by path; for a delete against a change the server names
where the deleting side moved the file (`Conflict::renamed`, from the
detection `diff?renames` uses, once per answer and only when such a
conflict exists, within `conflict_renames::RENAME_BUDGET`; a land runs it
after deciding to answer, outside its slot). It never moves the change
itself. The client follows an exact, unambiguous move in
`overlay::plan_conflicts` (the change is written at the new path, the old
one removed, through the stop's own journal), keeps the shape of the
others in `sides.deleted` (with the base, for `leep resolve --into TARGET
PATH`, which merges the change into the file it was moved to), and refuses
a plain `leep resolve` while the path still holds what the merge left
([ADR 0147](adr/0147-conflicts-name-where-a-deleted-file-went.md)). If the
base is not in the target's history, `sync` first rebases the unlanded
first-parent stack onto the head, one changeset at a time; a conflict there
stops with nothing changed. `restore`, `reset` and `stash` write files the same
way. Every write or delete of a repository path goes through
`WorkCopy::abs_for_write`, which refuses a path with a `.leep` or `.git`
component (in any spelling the filesystem folds together) and a path whose
directory on disk is a symbolic link, checked right before each write, so
neither a malicious server nor a crafted tree can make the CLI write outside
the working copy or into its control directories. `reset` and `amend` only
move the base, never a ref. `amend` is refused for a base in the target ref's
history (`merge_base(base, head) == base`). Snapshots are ordinary changesets,
so blob GC keeps what they reference.

**Merge, rebase, cherry-pick and revert** ([ADR 0019](adr/0019-merge-rebase-revert.md)).
These build local, unlanded commits from existing endpoints; `land` moves the
ref. `merge` calls `POST /v1/merge` with parents `[base, REV]`; `cherry-pick`
and `rebase` call `POST /v1/rebase` (a rebase uses the changeset's first parent
as the merge base, so only its own change is replayed). `revert` stores the
inverse of REV's change as a changeset whose parent is REV and rebases that
onto the base, which makes REV the base of the three-way merge. A clean answer
becomes the base through `overlay::apply`. A conflicted one is written like a
`sync` conflict (`overlay::plan_conflicts`, keeping the working copy's file where
there is no text merge), the base stays put, and `state.json` records
`merge_in_progress` or `pick_in_progress`. `commit` then supplies the message
and, for a merge, the second parent; `--abort` removes what the operation
added and resets hard. `MergeResponse::Conflicts` carries `clean` so the client
has the cleanly merged paths; the CLI checks that a server reported them.
`merge`, `cherry-pick` and `revert` go on with uncommitted changes on paths
they do not write (`overlay::keep_aside`, the 2026-12-28 amendment of ADR
0019): such a path stays out of the plan's writes (`Plan::keep`), a stop
records it in `kept_aside`, and the commit that ends the operation leaves
it out and names it. One with nothing to stop on records itself with its
writes (`overlaying.clean_op`, `Plan::clean_op`), so that a cut-off one is
given up by its own `--abort`, which puts back only its paths.

**Restack.** `leep restack` (`commands/restack.rs`) copies a stacked
branch's own commits onto the target as a new ref with the same
`POST /v1/rebase` calls, and finds where the target's squash of the lower
ref ends with the merge base counting squashes and `stacked::find_pair`.
No ref holds the copies until the last one; then one ref create publishes
them. A conflict is written like a cherry-pick's, plus a `restack` journal
in `state.json` that `--continue` and `--abort` read and that makes other
commands refuse (`Ctx::refuse_restacking`); the target is set to a name
the server refuses meanwhile, so an older client cannot land a part of the
copies. The journal records the paths a stop writes before it writes them:
`--abort` throws away only those and refuses before writing over anything
else, and `--continue` commits nothing outside them and the conflicting
commit's paths. FORMATS.md, "Restack journal".

**Bisect.** `leep bisect` needs no endpoint of its own. Its marks live in
`.leep/bisect.json` (`bisect.rs`), apart from `state.json`, and each step
recomputes the candidates (ancestors of the bad changeset minus ancestors of
the good ones) from paged summary logs, which list ancestors newest first by
generation: the bad changeset's log is read until no parent of a candidate is
left unseen, and each good changeset's log in step, down to the generation
reached, to tell which parents it contains. The walk is iterative and capped
(100,000 candidates, 1,000,000 entries read). The next candidate is the one
with git's bisection weight (the most even split of the set by what it has
in its history), and it is checked out with `materialize`. `commit`, `land`
and the other history-making commands refuse while the file exists.

**Ref log and undo** ([ADR 0018](adr/0018-ref-log.md)). Every successful ref
create, move or delete appends a row to `ref_log` in the same transaction (or
under the same lock, in memory) as the conditional update, so a ref never
moves unrecorded and a lost CAS writes nothing. Callers pass a
`RefUpdateContext` (actor, operation, message) to `MetaStore::cas_ref_logged`,
or one per step to `cas_ref_logged_chain`, which a land batch uses to move the
ref once while logging each land (ADR 0032):
`land` records `land`, the git bridge `import`, a check promotion `promote`,
and the server passes the token's name and the request's operation for
`POST /v1/refs/{name}` (`land`, `import` and `promote` are reserved so
clients cannot forge them). A move to a changeset the store does not hold
(never uploaded, or deleted by the changeset sweep) is a 404 that names it
and moves nothing: `cas_ref_checked` reads the target after its sweep rescue
(ADR 0059), so a move and a collect of the same changeset cannot both win
while the sweep's `--fence` exceeds the servers' `--request-timeout` (on
Postgres, plus `--meta-statement-timeout`) plus clock skew, as OPERATIONS.md
requires ("Blob garbage collection"). With `--request-timeout 0` nothing
bounds a move in flight, and both can win.
`GET /v1/reflog` and
`/v1/reflog/{name}` page the log newest first. `leep undo` is a client of
existing endpoints: it reads a ref's latest log entry and compare-and-swaps the
ref from its current value to that entry's old value, with operation `undo`,
through `cas_ref_checked`, so name rules, immutable tags, protected deletes,
forward-only protected refs and signature or review policies still apply and a
concurrent move is a 409. Undoing a land on a protected ref is therefore
refused; the CLI points at `leep revert`. Before the swap the CLI checks
whose moves it takes back and refuses someone else's without `--force`
(ADR 0018, amendment). It never touches the working copy. Undoing a delete recreates the ref, undoing a
create deletes it, and the redo of an undo is another undo. The log is
unbounded; every entry's targets are roots of the changeset sweep (ADR
0059), so what the log names is never deleted.

**Checkout** (`leep checkout`): the client resolves a rev to an id and lists
files under the requested prefixes (`GET /v1/files`, in pages of 10,000). It then fetches the
missing blobs through its local content-addressed cache and writes them. A
server that lists the `blob-batch` feature is asked for many blobs per
request (`POST /v1/blobs/batch`, up to 1024 blobs or 8 MiB an answer, a few
requests in flight, one for at most 64 blobs under 1 MiB; ADR 0111; the
features read from the `Leep-Features` header of an earlier answer, ADR
0120), so a cold checkout is a handful of round trips
rather than one per file. A server that also lists `blob-batch-zstd` is
asked for zstd records, and sends each blob that shrinks as its own level-1
frame, compressed on the fly under a semaphore of half its cores, raw when
that is busy, and kept in a bounded cache of frames by blob hash, so
clones after the first take a tree's frames from it
([ADR 0148](adr/0148-compressed-blob-batches.md)); the client
unpacks each one within its stated length. The client verifies each blob
against its hash and
leaves anything a batch did not bring to one `GET /v1/blobs/{hash}` per blob,
which is also the only path against older servers. Only
requested prefixes are materialized; other files are fetched on demand with
`leep cat`.

**Compressed JSON answers**
([ADR 0149](adr/0149-compressed-json-answers.md)). The listing pages and
the other large read answers (tree, log, diff, search, blame, the ref list)
are compressed when the client offers it: zstd or gzip at level 1, chosen
from `Accept-Encoding`, for a 200 `application/json` answer of a known size
from 8 KiB to 64 MiB on a route named in `compress::ROUTES`. The middleware
is the innermost layer, under the read permit and the request timeout;
streamed answers are never buffered and no other route is compressed. The
CLI asks for both codings, reads each JSON answer up to 1 GiB unpacked and
refuses a larger one, and reads the text of an error answer up to 1 MiB.
Requests are not compressed.

**CLI contract** ([ADR 0034](adr/0034-cli-exit-codes-and-json-errors.md)).
Every CLI failure is a `CliError` with a kind, and the kind alone decides the
exit code: 1 generic, 2 usage, 3 server or network (retry may work), 4 not
found, 5 conflict, 6 nothing to do (`commit`, `amend`, `stash push` only).
HTTP statuses map to kinds in one place, the client's `error_from`. With
`--json` an error is also printed on stdout as
`{"error":{"code","message","hint","retryable"}}`, `code` being the kind.
`docs/CLI.md` is the user-facing list. Colour and paging (`term.rs`) apply
only to human output on a terminal; JSON and piped output stay plain.

**Short ids** ([ADR 0035](adr/0035-short-changeset-ids.md)). A revision
argument is `@`, a full id, a ref or tag name, or 4 to 64 hex digits of a
changeset id. The CLI asks `/v1/resolve/{rev}` first, so a ref always wins,
then `GET /v1/resolve-prefix/{prefix}`, which `Repo::resolve_prefix` answers
from `MetaStore::changesets_with_prefix`: a bounded range scan of the
changesets' primary key (the prefix padded with `00` and `ff` bytes). Several
matches are a 400 listing up to 10 candidates; `leep log` prints 12-digit ids.

**Revision suffixes** ([ADR 0064](adr/0064-revision-suffixes.md)). Any of
those may end in git-style steps: `~N` (Nth first-parent ancestor), `^N` (Nth
parent, `^0` itself), chained left to right (`main~2^2~1`). The grammar is
`leep_core::revision`; `Repo::resolve` walks it on the server, `~N` by the
first-parent skiplist so a large `N` costs `O(log N)` reads. The whole string
is tried as a name first (ref names cannot contain `~` or `^`, but older refs
might). `@` and short ids are expanded by the client, which then sends
`<id><suffix>`; the MCP server shares that helper (`Client::resolve_rev`).
Malformed suffixes and reflog syntax (`@{...}`) are 400, a walk past a root 404.

**Merge**: three-way, per path, against the first of `merge_bases(ours,
theirs)`. That is `merge_base(ours, theirs)` unless a squash row applies
(once the store's `squash-held-complete-v1` marker is set): a changeset
that a `squash-of-v1` row of a squash only one side holds names, and that
only the other side holds, counts as common, so a branch stacked on a
squashed review tip merges against that tip, not against the squash's
parent ([ADR 0129](adr/0129-merges-know-what-a-squash-holds.md)). When one
side has nothing behind the merge base that the base lacks (`side_is_clear`,
up to 10,000 changesets, shorter side first), its walk is all it alone
holds, and the `squash-of-v1` and `squash-held-v1` rows of what it walked
find every such pair; otherwise the paint-down walk lists both sides.
`/v1/merge-base` answers the plain base and, asked with `squashes=1`, these
bases and the squash that makes them differ; where they differ `leep land
--squash`, which works from the plain base, refuses. Where no row counts,
the CLI looks for a changeset on the target with the tree of a commit of the
branch, merges the paths in between itself against both bases, and stops a
merge or squash that would lose what the branch did since (ADR 0129,
amendment of 2026-12-23). The line merge is `leep_core::text_merge`, shared
by the server and that check; leep-derive's `text_merge` prices and
schedules it.
Identical changes on both sides merge trivially. Text files merge by line
(`diffy`). Binary files and delete-vs-modify cases are returned as conflicts.
A text merge that would cost too much CPU is refused with an error, by a price
counted from the texts alone ([ADR 0122](adr/0122-text-merges-have-a-cost-limit.md)).
In a criss-cross (`merge_bases` finds more than one best common ancestor),
every path some base disagrees on is resolved against each base, and a path
whose answers differ is a conflict, never a silent pick
([ADR 0071](adr/0071-criss-cross-merges-check-every-base.md)). The review
rules on merges check every base the same way.

`merge_base(a, b)` is the common ancestor with the highest generation, ties
going to the highest id; no other common ancestor can descend from it. It is
found cheapest first: the deepest changeset on both first-parent chains, by
skiplist jumps (bounded at 64 reads), is a common ancestor and so a lower
bound; if it is `a` or `b` itself, or neither chain has a merge above it
(`last_merge-v1`), it is the answer. Otherwise a walk marks changesets newest
first by (generation, id) with the side or sides that reach them and stops at
the first one both reach, or when either side runs out; parents and
generations come from `Repo`'s ancestry cache or are read ahead in batches as
the log walk does (ADR 0030). `is_ancestor` rides the skiplist and falls back
to the same walk, but only below the newest merge on the descendant's
first-parent chain (`last_merge-v1`), and not at all when that merge is at or
below the ancestor's generation: above it there is only the chain the
skiplist already answered for
([ADR 0152](adr/0152-lands-far-behind-their-head.md)).

**Git mirror** (`leep-git mirror run`, [ADR 0046](adr/0046-live-git-mirror.md)).
A daemon outside the server, one per git remote, on the `/v1` API and the
system `git`; the server holds no git credentials, and its only git code is
the pure encoding of `leep-gitobj` behind its derived git ids (ADR 0090).
The mirror records its commit style in the store on first start
(`POST /v1/git/style`) and refuses to start against another, so its
commits are the ids the server derives. Every
cycle (1 s) it reads the newest ref log `seq`, and `GET /v1/refs` when it
moved; the remote's refs come from `git ls-remote` every 15 s or on
`POST /poke`. Per mirrored ref it compares the export `E` of the Leep ref `L`
with the remote ref `G`:
```
G == E                       in sync
G absent or G ⊂ E            git push E (no force: the remote takes only a fast-forward)
E ⊂ G, tip from git          import the new commits (POST /v1/blobs/missing, PUT blobs,
                             POST /v1/changesets), then POST /v1/refs CAS L → head
                             (land policy applies; fast-forward only)
E ⊂ G, tip from Leep         Leep moved back: report "rewound", never force
otherwise                    "diverged": push E to leep-diverged/<branch>, move nothing
```
The export is incremental and deterministic: a changeset becomes its first
parent's git tree with its own changes applied (only touched directories are
rewritten, only named blobs fetched), and the same commit `leep-git export`
writes, plus a `Leep-Changeset:` trailer for changesets made in Leep. Imports
build changesets with the importer's code, so a commit has one id however
often it arrives. A work directory holds the mirror's bare repository and an
append-only changeset-to-commit map. Because each decision uses only the two
current values and the map, a crash anywhere is recovered by the next cycle:
re-exports give the same commits, a push the remote already took is a no-op,
and the ref CAS lands an import once. Loop prevention: a commit is Leep's own
if the map lists it or its trailer names a changeset whose export is exactly
that commit; those are never imported, and imported changesets export to
their original commits.

Two opt-in additions ([ADR 0049](adr/0049-mirror-merges-and-land-branches.md)):
with `--on-divergence merge`, the "otherwise" row imports `G`, asks
`POST /v1/merge` for `[L, T]` and lands the merge by ref CAS from `L`
(land policy applies), then pushes it as a fast-forward; conflicts or a
refusal fall back to the report. The merge's author, message and timestamp
are functions of `L` and `G`, so a crash anywhere reproduces the same
changeset and commit. With `--land-branches`, remote branches
`leep-land/<ref>/*` are imported and landed with `POST /v1/land`
(`create: false`), which rebases them like an agent's land, then deleted
with an exact lease; conflicts and refusals stay in the status.

With `--ref-prefix review/` ([ADR 0061](adr/0061-mirror-ref-prefixes.md)) the
mirror also follows every Leep ref under the prefix as it appears, push-only:
never imported, merged or landed onto. A rewrite in Leep (rebase, squash) is
pushed with a lease, and a Leep delete deletes the branch with a lease, but
only when the ref log shows the Leep ref held the remote's tip; a branch
someone pushed to is reported and left alone.

A `--ref` can make the remote its source of truth
(`--ref main@git`, or `--primary git` for every `--ref`; needs `--import`;
[ADR 0062](adr/0062-git-primary-refs.md)). Two rows change for such a ref:
"rewound" becomes `restored`, a fast-forward CAS of the Leep ref to the
remote tip's changeset; and "otherwise" imports `G` and asks
`POST /v1/refs/{name}/rebase-onto` (with the merge base it read as
`expected_base`, and a land id derived from the pair) to replay Leep's
unpushed lands onto it and move the ref once, inside the ref's land
coordinator so no land is lost to the race, then pushes the result as a
fast-forward. A conflict or a refusal reports `diverged` with the paths
(Leep's side still goes to the diverged branch, for the merge in git) and
the same pair is not asked about again until a side moves; a stale base
(409) is read again. With `--import`, a prefix ref is two-way: a person's
commits on top of the branch are imported as a fast-forward of the Leep ref;
when an agent rewrote the ref as well, they are imported and landed onto it
with `POST /v1/land` and the branch is pushed with a lease on the exact tip
imported; a conflict reports and moves nothing. A branch deleted on the
remote deletes the Leep ref only when its tip, or a rebased copy of it, is
in a mirrored `--ref`'s history; otherwise the ref is kept and reported
(`deleted-on-remote`) and the branch is not pushed again until the ref
moves. With `--github-reviews` ([ADR 0063](adr/0063-github-reviews.md)),
after each remote poll the mirror reads the open pull request of each
two-way prefix ref's branch and its reviews, keeps the latest per login,
and posts the matching Leep review (`approve` for an approval of the
current head, `reject` for changes requested, `withdrawn` for a dismissal
or a stale approval) for the principal a mapping file names, on every
changeset of the ref's unlanded stack, through a `review_for` token; it
recognises its own reviews by their `source` and never changes one a
person posted directly, and keeps no record, so a failure is made good by
the next poll. The review gate of ADR 0011 then holds without a second
approval. With `--github-pulls` and `--github-checks`
([ADR 0114](adr/0114-github-native-sync.md)) the mirror also opens, updates
and closes (on landing or deletion) a pull request for each pushed prefix
ref, owning only those carrying its body marker, and posts the finished
GitHub check runs and statuses of each pushed commit as Leep checks
(`github.<name>`) on its changeset. Each ref is asked about less often the
longer nothing changes, under a cap on requests per hour.

**Rebase onto** (`POST /v1/refs/{name}/rebase-onto`, the server half of
ADR 0062's replay; the mirror half is not built yet). It queues on the
ref's land queue (forwarded to the lease holder under
`--land-coordination on`, ADR 0056) and runs alone between land batches, in
arrival order with them:
```
rebase_onto(name, onto, expected_base, land_id?):
  refuse: bad name, tag, ref under --protect-ref (422, not_forward:
          protect the branch on GitHub instead)
  enqueue on queue(name) behind the lands already there
leader: lands → land_batch as above; a rebase-onto → alone:
loop (≤32 attempts, same lifetime as a batch):
  head ← get_ref(name)
  land_id recorded? → its result: the head it moved to, and the copies on
                      the first-parent chain from there down to onto
  merge_base(head, onto) ≠ expected_base → 409 (the caller reads again)
  expected_base == onto → nothing to do (Moved at head)
  land policy on new_history(onto, head)   # git's changesets, not the stack
  expected_base == head → move to onto
  else replay the first-parent stack head..expected_base onto onto, as a
       land replays (staged; one copy each, leep.rebased_from)
       conflict → Conflicts{onto, conflicts, clean}; no changeset stored
  store staging; CAS(head → top) logged once, operation git-mirror, the
  land id recorded with onto as its changeset; lost → backoff, redo
```
A land that reached the server before the replay is in `head`, so it is in
the stack and gets a copy; one after it replays onto the result. The answer
pairs each original with its copy, which agents holding the originals find
through the rebase link as after any land.

## 7. Caching tiers

```
client ~/.cache/leep/objects   (per machine, shared by all jobs on it)
   → server CachedBlobStore    (bounded LRU, per instance)
      → durable BlobStore      (S3 / MinIO / filesystem)
```
All three tiers are safe without invalidation, because keys are content
hashes.

Above them each `Repo` keeps decoded tree nodes (ADR 0066) and hands every
reader the cached node itself (`Arc<TreeNode>`): a lookup, listing or diff
borrows the entries it needs, and only building a tree copies, once, the
directories on the changed paths. The root tree of each changeset read or
created is kept in the ancestry cache, so a listing or diff of a changeset
seen before makes no metadata read for it. Verification and repair, which
replace damaged rows as they go, read roots from the store each time.

The client cache also keeps changesets as `GET /v1/changesets/{id}` answered
them, under `changesets/` keyed by id and checked against it on read
(ADR 0082), so `leep show` of a changeset shown before makes no request for
it. Only display reads them; whether a server has a changeset is always asked
of that server.

The filesystem store has two layers of its own (ADR 0029):

```
FsBlobStore.get(hash)
   → loose file <root>/<2 hex>/<62 hex>          (puts and small batches land here)
   → packs/*.idx  (in memory as file bytes, searched in place: hash → pack, offset, base; minus tombstones)
        → decoded-object cache (64 MiB, per store) → delta chain in the .pack
```
Since ADR 0068 a `put_many` of at least 16 new objects (a land batch's
tree nodes and merged contents, a batched import; a create's tree nodes
stay loose) writes them as one pack
instead: whole zstd frames in hash order, built in memory, the `.pack` and
then the `.idx` published through synced temp files and synced renames,
durable before `put_many` returns, and added to the process's view without
a rescan. `put_rescuing_many` leaves the hashes it packed out of its flush.
A pack write holds `packs/write.lock` shared, and a repack holds it
exclusively while it deletes unindexed packs, so it never deletes one about
to be published. The server merges these packs in the background
(`--background-repack`): while more than 32 packs are searched, it merges
the packs of the lowest size class (`floor(log4(objects))`) that holds at
least four, up to 64 packs and 1 GiB, packs over 256 MiB left to
`leep-server repack`, with a `RepackMode::Planned` repack of exactly those
packs on a nice-19 thread, without a history walk. Each object is rewritten
at most once per class, and at most about 32 packs below 256 MiB are
searched. Reads in the process stop
searching the merged ("superseded") packs at once; they are deleted a fence
later. Each repack step takes the repack lock, so merges follow each other
while earlier cleanups wait out their fence.

**The server writes deltas itself** (ADR 0100). Given a `Repo` to walk,
the same background task counts, at most once a minute, the loose objects
and the live objects of *whole packs* (packs whose index has no delta
record: what `put_many` writes; each pack's details are read once and
cached by id; packs a delta repack wrote are listed in `packs/considered`
and never count). Past 1,024 objects or 32 MiB, or after 30 minutes of
waiting, it takes a batch (the oldest whole packs, then loose objects,
within 1 GiB, 500,000 objects and 256 packs), walks its history with
`pack_order_where_late` (wanted: the batch; passed through: any loose
object or whole pack the check listed, and where the walk would stop, a
root tree loose now or in a pack written since, so a land during the check
does not end the walk at its head, and the land's tree is entered there so
the objects the check listed under it, stored before its root, get their
bases; the walk stops at changesets whose root
tree is in a delta pack) and publishes a `RepackMode::Incremental` repack that merges the
batch's packs besides the geometric plan (leaving other whole packs for
the next batch, a tick later). Its write order
(`write_order_redelta`) keeps the base of each frame that was a delta and
gives each frame that was whole the walk's base, pulling chains of bases
forward so every base precedes its deltas; so import and land frames are
compressed once, to the size `--full` gives. With the delta repack on, the
tiered merge plans whole packs and delta packs apart. An object store
(no incremental repack) gets a `Full` repack instead, once the waiting
bytes are a quarter of the store, at most once a day by the time kept in
`packs/.last-full`. The bytes all pending cleanups will free are capped at
half the live store (64 MiB to 4 GiB), merges under 64 MiB exempt; the
fence is unchanged. The write path is unchanged:
lands still write whole level-1 frames and never wait for the task.

**Delta packs are consolidated** (ADR 0107). Packs stay self-contained (a
delta's base is in its own pack, ADR 0039), so a delta run stores the
first new version at each path whole when its previous version is in an
older pack. When no delta run is due, and after each delta run, the task
judges its delta packs no larger than `--auto-repack-consolidate-max-bytes` (2 GiB), smallest first up to 2 GiB in all (half the ceiling on bytes waiting for cleanup): a walk of the
history since the largest of them (`pack_order_where_late`, wanted: frames
stored whole in the other packs; passed through: those packs, loose
objects, whole packs, as the check listed them, and where the walk would
stop, a root tree loose now or in a pack written since, so a land during
the check does not end the walk at its head) lists those frames with their
previous versions,
and the saving is measured by compressing a sample of them; the walk runs
again only once a 64th of the packs' bytes was written whole since the
last, and a failed one backs off (a minute, doubling, up to 6 hours). Past
an eighth of the packs' bytes, or a 64th once the packs holding it are a
day old (by their files and records, so restarts keep the clock;
tombstoned bytes count too), an incremental repack merges exactly those
packs (`fold_only`: none written since the walk), giving each listed
whole frame the walk's base (`write_order_redelta`) and copying every
delta frame; the chain cap holds where chains join. Where the walk would
stop at a root tree that is in no store (a lazy create's: a fast-forwarded
stack's members, a head moved by a plain ref update), it goes through
that changeset's derived nodes, kept encoded by the walk (a hard cap of 86 MiB)
and listed only if stored since; a node based on an unstored one takes
its base, and a tree it cannot read or derive ends the walk there (or,
a parent's, is lost as a base) with a warning. A walk cut short so is
flagged (`PackOrder::truncated`), logged and counted: its figures are not
remembered for the pack and stand only for a back-off (as a failed
walk's). A walk stopped by `walk_limit` is flagged apart
(`PackOrder::limited`), logged and counted, but remembered: a walk again
from the same refs takes the same changesets. The largest pack's own history (up to
`walk_limit` changesets) is walked once per pack and process, or again
after a back-off if cut short, which finds frames older
merges left whole next to their bases, so upgraded stores need no manual
`repack --full`. A delta run also compresses again the whole frames of the
land and import packs it takes (level 1) instead of copying them.

**Segment blobs stay loose** (ADR 0108). Derived-data and GC mark segment
blobs are compressed already, never a delta base and short-lived, so the
delta runs, an object store's scheduled full repack and `leep-server
repack` leave them loose (`RepackOptions::leave_loose`: loose objects no
walk lists whose bytes start with one of
`leep_derive::segment_blob_prefixes()`, passed as data since `leep-store`
does not know the kinds), and GC deletes their bytes at once instead of
tombstoning them in a pack. The task reads the first bytes of each new
loose object once (at most 4,096 a check; a failed read is retried later
and the object counts as waiting meanwhile) and does not count those as
waiting, so they never start a run. A file a walk lists is packed whatever
its bytes. GC bounds them (gauges `leep_repack_left_loose_objects` /
`_bytes`); `--repack-leave-segments-loose off` packs them as before.
`cargo test -p leep-e2e --test storage_size` (ADR 0101) holds a default
server's settled size per land and its ratio to Git under budgets in CI,
and `leep-soak --max-blob-store-ratio` bounds `leep_blob_store_size_ratio`
in a soak.

**Retirement is durable** (ADR 0080). Once a repack (background merge or
`leep-server repack`) has published the pack that replaces others, it
appends them to `packs/retired` (`<id> <unix seconds>` lines; in a bucket
the object `packs/.retired`, rewritten whole, then `packs/.gen`). Every
view reads that record before the tombstones and the directory, and its
stamp is one of the pack-set stamps, so no process scanning after the
append searches or plans a retired pack: not this one (which also keeps
the in-memory "superseded" set as a fast path), not another server, and
not this one after a restart. A retired pack's live objects are all in a
published pack, and it is deleted only by a lock (or lease) holder at least
a fence after it was retired: by the merge's own cleanup while the process
lives, otherwise by `retire_sweep`, which runs at server start, at every
background tick and at the start of `leep-server repack`, and which also
deletes `.tmp-*` files and packs without an index. In a tick the cleanups
that are due run first: a sweep first would delete a delta run's pack that
a consolidation had merged, and that run's cleanup, its pack gone, would
keep the loose copies it packed for the next run to pack again. The sweep
then waits while a due cleanup is put back for the lock, and while it
would delete what a pending cleanup replaced (it counts whole seconds on
the wall clock, the cleanup its fence on a steady clock from a moment
later), until that cleanup comes due. A cleanup that fails does not hold
it up. A repack's temp files
are deleted on its error paths too. Before this, "replaced; delete after
the fence" lived only in the merging process, so a restart inside the fence
left the replaced packs published, searched and merged again, copying their
objects once more per restart.

`leep-server repack` moves loose objects into a pack: a file version is
stored as a zstd delta against the previous version at its path, a tree node
against the same directory in the first parent, chains capped at 63 (32
before ADR 0101: a read decodes at most 64 frames, what every reader since
ADR 0029 follows; readers now accept 256, so a later writer can go
further). By
default it is incremental (ADR 0039). It walks back from the refs only
through changesets whose root tree is still loose, packs the loose objects,
and merges the smallest packs by a geometric rule, so the pack count stays
logarithmic and at most `--max-packs`. Merged entries whose base does not
change are copied frame for frame. `--full` walks all history and rewrites
everything into one pack. The walk and the writer hold each hash once and
name objects by `u32` ids (a sorted table of the run's objects, whose ranks
are the ids, and `leep_core::intern` in the walk), about 140 bytes per
object for a full repack. Compression runs on one thread per CPU; a single
writer thread picks each frame in order, so the pack's bytes do not depend
on the thread count. Backups copy packs as files
(`leep_store::packfiles`, `sync::sync_packs`) before the object-by-object
copy, which then finds the packed objects present. They do not copy the
source's tombstones: the pool keeps every object an older snapshot may
name, since the changeset sweep can delete changesets (ADR 0026, ADR 0039,
issue #155). A restore copies the pool's own tombstones, if any. A read
decodes the chain iteratively and checks the result against its hash. GC
deletes a packed object by appending a tombstone; the next full repack leaves
it out. Having removed its copies, a delete looks at the packs once more, for
one a repack running beside it published meanwhile (ADR 0029). A store reads a pack published by another process on its next miss
(ADR 0070): the view records stamps of `packs/` (inode, modification time)
and of the retired record and the tombstones file, taken before its scan,
and a miss `stat`s all three and rescans only if one changed, or if the view is unconfirmed (its
directory time within 2 s of its scan, so a change in the same timestamp
tick could hide; rescanned at most every 100 ms). Concurrent misses share
a scan, and the tombstones file is read only when its stamp changed. On
Unix a view keeps the file it read open, and while the file at the path is
that one, no smaller than what was read, a scan reads only the lines added
since (issue 162). A scan that lists a pack the view does not have reads
it whole, since lines naming that pack id may come before. Views share the
sets of deleted hashes, adding to them in layers rather than copying them.
`BlobStore::get_exact`, which tree reads and a changeset's content checks
use after a miss, scans once more before answering "absent"; existence
checks before an upload trust the stamps. An index (ADR 0038) keeps
the hashes in a sorted column behind a 256-entry fanout table. Each hash then
has a record whose field widths are chosen per pack, about 45 bytes per
object in all. The store keeps index files in memory as they are on disk and
searches them without decoding. Indexes in the original 96-byte layout still
read, and a full repack rewrites them. A store checks an index's structure
when it first opens the pack, on several threads for large indexes.

**Cold reads.** A chain's frames were written with the changesets that made
each version, so they lie far apart in the pack; reading them one at a time
from a cold disk waits once per frame. A read plans the chain from the index
first and asks the kernel for every frame at once (`posix_fadvise
WILLNEED`, Linux only, advice only). Walks that know many objects before
reading any (the file listing, tree diffs, blame's file versions) use
`BlobStore::get_many`: the filesystem store splits it over up to 16
blocking tasks that each prefetch all their chains before decoding, the
cache serves its hits and forwards the misses in one call, and other stores
run 32 `get`s at a time. `list_files` and `diff` walk the tree breadth first
and read each level (up to 1,024 nodes) with one `get_many`, so a cold walk
waits on the store about once per level rather than once per directory.
`BlobStore::get_many_passing` answers the same but keeps nothing new: the
blob cache serves its hits without counting them as uses and does not keep
its misses, and the pack readers decode through their cache of decoded
objects without adding to it or reordering it; what one call decodes goes
to a cache of that call's own (4 MiB for the whole call, shared by its
tasks, dropped with it), so the objects of a delta chain the call asks for
decode the chain about once. Only the derived segments pass's content
liveness walk uses it (`Repo::passing_caches`): it reads every tree node of
a 14-day window of heads, which would otherwise fill the blob cache with
nodes nothing reads again and push out what lands and reads use. A node it
misses is asked for again with `get_exact` (ADR 0070), which keeps what it
finds; that is rare (a pack another process published a moment ago). It
does not touch GC.

The walk's reads start at 64 nodes a call in each level and double, over
narrow nodes, up to 1,024: on the object store a call is one plan of
ranged fetches, and 64 nodes at a time fetched the frames a level's chains
share again and again, in many times the requests and bytes. How wide a
node is shows only once it is read, and a level read in pack order holds
the versions of one directory side by side, so a read grown over narrow
nodes could be 1,024 versions of a wide one. The walk therefore asks the
store for each node's length before it reads: `BlobStore::read_lens`
gives the length a packed store's index records for the packs it has
already listed (never a scan or a request; the default and loose objects
give none, and wrappers pass it on). A batch of reads takes nodes until it
holds 1,024 of them, 262,144 entries, or 8 MiB of nodes as read,
decompressed (an entry takes at least 35 bytes, so fewer entries than
that), and a
read that takes a node of unknown length takes at most 64, as before. As
for the other walks, a read after wide nodes asks for only as many as
`BATCH_ENTRIES` entries of that width. The versions of one directory (one
delta chain in a repacked store) sit far apart in a level found head by
head, so the walk asks the store how it reads best first: `BlobStore::read_order`
gives the positions of a list by pack and offset in the packs a packed
store already knows (never a scan or a request; the default is the order
asked, and wrappers pass it on). Each level is read in that order, but what
is found where is decided by the level's own order, as before: a file or
subdirectory first met in the level goes to the earliest node in it that
holds it, once the whole level is read, so the numbers the walk gives (the
places of a content segment's rows, newest head first) do not change.
On the object store, `get_many_passing` looks for loose copies a few at a
time as `get_many` does, then reads the packed rest together: it plans
every chain, fetches the union of their frames, and decodes the objects
one after another, so a frame is fetched and a base decoded about once per
call. A round takes objects until it holds 8 MiB of frames; past that the
rest go in further rounds. Its frames are fetched in ranged reads of their
own, not `object_store`'s `get_ranges`, which merges ranges up to 1 MiB
apart and would hold the whole span: frames at most 512 KiB apart share a
read, no read spans more than 8 MiB, gaps included, and the reads go in
groups spanning at most 8 MiB together, each dropped once its frames are
copied out. A round so holds its frames and one group, about 16 MiB. A
pack that answers 404 was repacked away since the view: `packs/` is listed
again and what the call has left is planned on that view, which holds the
pack that replaced it, up to twice a call. An object the view does not
hold, a frame a later plan needs that was not fetched, or the objects of a
pack still gone after the second listing are read alone, as `get` reads
them, 32 at once.

The object store backend (ADR 0040) reads the same packs from the bucket:

```
ObjectBlobStore.get(hash)
   → GET blobs/<2 hex>/<62 hex>                     (puts and small batches land here; ADR 0068 packs land batches)
   → packs/*.idx  (fetched once, kept in memory; minus packs/tombstones/<id>/<hash>)
        → decoded-object cache → one batched ranged GET of the chain's frames in the .pack
```
With no directory to watch, a miss lists `packs/` and its tombstones again
at most every 5 s, which is safe because a repack deletes loose copies only
after a fence of minutes, and a read that finds its cached pack deleted
lists at once. Since land batches publish packs (ADR 0068) a miss may also
list `packs/` alone and load only new packs: every publisher rewrites
`packs/.gen` after its index and before it returns (ADR 0070), and a miss
reads that stamp (one GET per 50 ms per process) and lists only if its
contents changed since the view's listing; a bucket without the stamp is listed
on every miss, as before. Each listing also GETs `packs/.retired` (after
the stamp, before the LIST) and leaves the packs it names out of reads
and merge plans. `get_exact` lists once more after a miss.
`contains` HEADs the copy's tombstone and the pack's index, so it is exact
across processes as GC needs. Tombstones are one empty object each, so GC
deletes never contend, and a lease object (`packs/repack.lease`, conditional
create and renew) replaces the repack lock.

Planned: a regional cache tier, the same server binary in a
read-through mode against an upstream server. Strict tiering means a cold
regional cache cannot stampede the origin. The server's cache reports hits,
misses and occupancy as Prometheus metrics (see [OPERATIONS.md](OPERATIONS.md)).

## 8. Concurrency and consistency

- Only refs need coordination. `cas_ref` is a single conditional SQL statement
  (an `UPDATE … WHERE target = expected` or an `INSERT … ON CONFLICT DO
  NOTHING`), never a read followed by a write. Its ref log row is inserted in
  the same transaction, only when the statement changed a row.
- Changesets, blobs and derived values are written idempotently. Duplicate
  writes from racing servers are harmless. Batched derived writes insert in
  `(kind, key)` order, so two batches that share rows (claims for the same
  blob from two uploads) queue on each other's row locks instead of
  deadlocking (ADR 0031).
- Durability follows references: a changeset is stored only after every blob
  it names survives power loss. `BlobStore::flush(named)` makes a store's
  recent writes and the named blobs durable, and `flush_blobs(hashes)` only
  the given ones; tree writes flush together with the contents their
  changeset names (`flush_blobs`), and a land batch flushes the blobs it
  stores before its metadata write. A blob a store wrote as part of a pack
  (`BlobStore::put_many`, ADR 0068) is durable when the call returns and is
  left out of the flush. The filesystem store defers its
  directory fsyncs to the flush, so an upload is answered before its
  directory is synced (ADR 0044). It tracks each shard directory on its own
  and a flush syncs only the directories it needs, sharing syncs already
  running, so a create waits for its own directories and not for other
  requests' uploads (ADR 0048).
  Concurrent loose puts share their file syncs (group commit, ADR 0076):
  a put with company joins a batch that waits `--blob-fsync-window` (2 ms),
  is made durable by one `syncfs` (Linux 5.8+; an fsync per file elsewhere)
  and only then renamed into place, so a blob is still under its final name
  only once its bytes are durable, and a put still returns only after that.
  `POST /v1/blobs/missing` checks fences, then existence
  (`BlobStore::contains_many`), then claims, each phase for all hashes in
  batches.
- A blob may be orphaned if a client uploads it and never commits, and tree
  nodes or merge blobs may be orphaned if the changeset that would reference
  them fails to store. `leep-server gc` reclaims them in two fenced phases:
  it marks everything reachable from every stored changeset (not only refs, so
  unlanded changesets survive), *condemns* unmarked blobs older than a grace
  window (default 24h) by writing `blob-condemned-v1`, waits a fence (default
  15m, longer than the servers' `--request-timeout` plus their statement
  bound), re-marks, and deletes the
  blobs still condemned. A condemned blob is reported missing by
  `POST /v1/blobs/missing` and rejected by `POST /v1/changesets`, so clients
  re-upload it, and an upload rescues it; collect orders its delete against
  uploads with a two-flag handshake in meta. Grace and fence together make GC
  safe beside running servers, with no residual race. See ADR 0008 and
  ADR 0012. The mark is incremental (ADR 0033): each run records what it
  walked, written so a mark always vouches for everything below it, and the
  next run walks only changesets with no mark and stops at marked tree
  nodes. A changeset with no `root_tree` row has its root computed for
  that run: the mark stores no `root_tree` row for the changesets it
  computes, so a bad read cannot become a stored root the next runs trust;
  deriving a lazily created node may still store a missing row of the
  node's holder, as elsewhere (ADR 0069). The record is a few immutable
  segments of sorted 32-byte hashes in the blob store, each a post-order prefix of one run's marks published only
  once durable, merged geometrically up to a cap and named in order by one
  `gc-mark-segments-v1` row, which only a compare-and-swap rewrites (so a
  run that outlived its lease cannot overwrite a newer record); a reader trusts the longest prefix of them it
  can read, so a lost segment only means more walking, and lookups are
  exact (ADR 0103). Stores GC'd before that keep `gc-mark-v1` rows, which
  count until `gc --retire-mark-rows` imports and deletes them. Ref moves never force a full walk, and a
  marked object stays marked even after the changeset sweep deletes the
  changesets that used it, which only keeps it; `gc --full` walks
  everything anyway, and keeps the trees of changesets deleted within its
  required `--backup-fence`. Blob GC and the changeset sweep hold the
  store-wide `gc` lease (ADR 0056 scope `gc`), so no two run at once, and
  refuse a fence the servers' timeouts do not cover. Derived segments (ADR
  0104) are read from their manifest in condemn and again in collect: a
  live segment's blobs are never condemned, retired ones are collected like
  orphans and reported apart, and while a manifest does not decode GC keeps
  every blob that starts like a segment and collects the rest. Condemn
  ends by deleting `blob-claim-v1` rows older than its grace plus fence,
  each conditional on the value it listed so a claim refreshed meanwhile
  stays (ADR 0012, "Pruning claims").
  [ADR 0059](adr/0059-unreachable-changeset-gc.md) deletes changesets no
  root reaches (refs, every ref log entry, landed-copy scan windows with
  each copy's chain of originals, attestations, mirror maps, a grace
  period) by the same condemn, fence and
  collect protocol (`gc --unreachable`, off by default, behind the gate of
  its section 11). **Changesets are deleted only by that sweep**, children
  first, a batch per transaction, keeping every condemned ancestor of
  anything it does not delete, so the stored set stays closed under
  ancestry at every instant; `verify` checks it (`stored_parent_missing`).
  Phase 1 is everything a server must do before a sweep may run beside it:
  `changesets.stored_at` (migration 0007) ages changesets by the store's
  clock; every writer that is about to make durable something naming an
  existing changeset (a child, a land, a rebase or merge, a ref move, a
  signature or review, a git mirror map) first reads its fence state and
  rescues it and its condemned ancestors (`Repo::rescue_changesets`;
  a land its stack's rebase chains, and a ref move during a sweep those
  of its target's whole scan window, by parent hops as the mark's,
  ADR 0059 section 1),
  reading the `gc-fence-active-v1` flag at most every 10 s, so the check
  costs nothing while no sweep runs. Land batches run detached from their
  requests, so each attempt reads the flag uncached before its swap, and a
  batch gives up with a retryable 409 after `MAX_BATCH_LIFETIME` (60 s),
  which bounds how late it can move a ref after its fence read. A keyed
  land retry whose original is not stored is answered from its land id
  record. `changeset_reach::mark` keeps `cs-reach-v1` rows, the incremental
  reachability the sweep uses. `/v1/ready` lists `changeset-rescue`.
  `gc --unreachable --dry-run` measures what the sweep would reclaim.

## 9. Failure model

| Failure | Effect | Recovery |
|---|---|---|
| Server instance dies mid-request (SIGKILL included) | No partial mutable state: refs move by one transaction, everything else is written idempotently, so a request leaves at most unreferenced blobs, tree nodes and derived rows | Client retries; every write is idempotent and a repeated `land` finds its earlier result |
| The server coordinating a ref's lands dies or stalls (`--land-coordination on`) | Its lease is not renewed; lands forwarded to it get no answer and are asked again, never batched elsewhere while the lease is live | Another server takes the lease once its last renewal is a TTL (2 s) old; the crash test checks every agent lands again within the TTL plus 2 s of a SIGKILL; a stalled leader resuming finds its lease gone and hands its lands back. A graceful shutdown releases leases at once (ADR 0056) |
| Store call errors | The request fails with 500 (or 409 when the swap lost); nothing it did is rolled back, and nothing needs to be | Client retries |
| Store call applies, then reports an error (lost commit acknowledgement, timeout after commit) | The write may exist. For a blob, changeset or derived row that is harmless. For `cas_ref` the caller cannot tell | `land` reads the ref again and recognises its own result (by land id at any age, ADR 0057; otherwise within the last 1024 changesets); other ref callers must read the ref before repeating |
| Request cancelled by `--request-timeout` or a client disconnect | Same as a dead server for the work it had done; it performs no further writes, though a Postgres statement already sent runs on until it ends or `--meta-statement-timeout` (the request timeout plus 5 s by default) cancels it, and a SQLite commit that already has the write lock finishes (a write still waiting for it is not made, ADR 0151) | Client retries |
| A Postgres session whose client sends nothing more, or whose answers stop arriving (ADR 0160) | Postgres ends a transaction that waits over 30 s for its client's next statement, rolling it back, and notices a client that is gone in about 25 s (session settings asked on every connection; `backup`, `restore` and migrations turn the idle limit off for their own transactions). A lease call is cut off after 5 s, and its connection is closed unless it answers a ping within 5 s more. A coordinated land not batched here is answered by `forward_wait` | The cut call or request fails as `DatabaseUnavailable` (503); a land retried with its land id finds its record |
| MetaStore unavailable | Writes and uncached reads fail | Fail fast with 500; no local fallback |
| Coordination writes fail or are slow (sessions, ADR 0095) | `leep who` goes stale and answers carry no notices (ADR 0096); every other answer is unchanged: session updates follow the answer they ride on (a create waits at most 250 ms for its own, notices at most 150 ms), and failures are counted in `leep_session_hook_errors_total` and `leep_notices_omitted_total`, never returned | Nothing to repair: the next commit, heartbeat or sweep catches up; the tables can be dropped without losing history |
| Review overlap work is slow or fails (ADR 0140) | A land on a review ref goes without `review_ref` notices after 50 ms; a ref whose history cannot be read is left out for five minutes, logged once per head; the background stops while reads fill the `log_filtered` class | Nothing to repair: memory only, worked out again on the next command |
| BlobStore slow | Cache tiers absorb repeated reads | — |
| Land CAS contention | Bounded retries, then an error | Client retries `land` |
| Server started on a database from a newer release, or whose applied migration was edited | The store refuses to open (`database schema vN is newer than this server`), before any write | Upgrade the server; never edit an applied migration (ADR 0023) |
| Server started on a store whose rows use a format feature it does not know (`store_features`) | The store refuses to open, naming the feature, before any read of a row | Upgrade the server (ADR 0055). Servers from before the table cannot check it, so finish a rollout before running `compact-changesets` |
| A land's follow-up that closes review requests fails, times out or dies with the server | The land already answered and the ref already moved; the follow-up only updates `review_requests` rows, each in one conditional statement, so at worst some requests stay open (ADR 0086) | The next listing closes those whose changeset is on the ref's first-parent chain, or whose reviewed change a changeset among the ref's newest 64 copies or lands byte for byte (ADR 0087); others stay open until withdrawn |
| Migration fails or the migrating process dies mid-run | Every pending migration and its `schema_migrations` row run in one transaction: the database stays at the version it started at | Fix the cause and start again; concurrent starters wait on the lock and find the work done |
| Data damaged at rest (bit rot, a bad restore, a hand-edited table) | Content-addressed objects fail their hash check on read; derived rows without one can answer wrongly and silently (ADR 0021) | `leep-server verify` names every damaged object and row; `repair rederive` rewrites derived rows, and blobs and changesets are restored from backup (OPERATIONS.md, "Verify and repair") |
| Backup taken while servers and GC run | The metadata snapshot is one instant; blobs are copied after it, and a blob the snapshot needs cannot have been deleted (ADR 0012), so the backup restores. A backup whose check finds a missing blob is sealed as failed, exits 1, and `restore` refuses it | Alert on `leep_backup_last_run_ok` and the last-success age; take another backup (ADR 0026) |
| Disk, volume or database lost | Everything since the last backup's snapshot instant | `leep-server restore` into fresh stores, `verify --full --rehash`, start servers (OPERATIONS.md, "Backup and restore") |
| `gc` killed at any point | Rows it wrote are harmless (a condemned blob is re-uploaded on demand, an announced delete is closed by the next collect); no reachable blob was deleted | Run `gc collect` again |
| `repack` killed at any point | Before the index rename nothing is published (an index-less pack is garbage; a temp file is deleted on an error, left only by a kill); after it every object is in the new pack and perhaps also loose, moved aside, or in an old pack. Once the replaced packs are retired (ADR 0080, milliseconds after the index rename) no process searches or merges them again. Every object reads throughout | Run `repack` again, or start a server: the sweep deletes the garbage, and the retired packs once their fence has passed; a server's first sweep and `repack` put moved-aside copies back |
| A land batch's pack write killed or failing at any point (ADR 0068) | Before the index rename (or upload) nothing is published: temp files or an index-less `.pack` are garbage. After it the pack's objects are stored but no changeset names them yet. Every stored changeset's objects read throughout | Nothing: the land is retried and writes its objects again; the next repack deletes the garbage |
| The server killed with background merges waiting for their fence | The merged packs stay on disk beside the merged pack, retired (ADR 0080): every object is in both, but no process searches or merges the retired ones again | Nothing: the sweep of the next server start (or background tick, or `repack`) deletes them once their fence has passed. A kill in the milliseconds between a merge's publish and its retirement leaves them unretired; the next merge folds them in |
| `repack` of an object store killed at any point | Before the index upload nothing is published (an index-less `.pack` or an incomplete multipart upload is garbage); after it every object is in the new pack and perhaps also loose or in an old pack. Every object reads throughout. The lease stays until it expires (10 min) | Run `repack` again after the lease expires: it deletes the garbage (once older than the lease) and finishes |

**What each backend guarantees.** "Applied" means durable against a process
kill; the SQL backends and the filesystem store also survive power loss
except where noted.

| Backend | Atomic unit | Killed or cancelled mid-call | Error after the call applied |
|---|---|---|---|
| `MemoryMetaStore`, `MemoryBlobStore` | One call, under a lock; a ref and its log entry share the lock | Not durable | Cannot happen |
| SQLite (WAL, synchronous FULL) | One transaction per call, which plain upserts that wait together share (ADR 0151); `cas_ref_logged` changes the ref and appends its log entry in one | The open transaction rolls back (the next writer sees nothing of it); a committed one is durable. A connection whose transaction an error ended (no room, I/O) is closed, not used again; an in-memory store keeps its only one and refuses transactions until a restart | Only when the error is raised while `COMMIT` is in flight; the caller must treat any `cas_ref` error as unknown |
| Postgres | Same, one transaction per call, plus an advisory lock for log order | Killed: the connection ends and Postgres rolls the transaction back. Cancelled: the call's transaction is rolled back before its connection is used again (`leep-meta/src/transaction.rs`), unless its `COMMIT` was already sent; then it may have applied. Committed work stays | Connection lost after `COMMIT` was sent: the commit may have applied |
| Filesystem blobs | Write a temp file, fsync it (or, for puts that arrive together, one `syncfs` for the batch, ADR 0076), rename it into place. The shard directory (and the root, for a shard this process has not synced it for) is synced by a later flush that covers the blob: every changeset write first flushes the nodes it wrote and the contents it references, and a backup flushes everything (ADR 0044, ADR 0048) | A blob is never visible partly written; a crash before the rename leaves a `.tmp-*` file that is never listed, read or counted as the blob and never removed (safe to delete when older than the request timeout). A power loss can drop a blob whose put was answered but that no stored changeset names yet; never one a stored changeset names | A put that errors after the rename leaves a whole blob; repeating it is a no-op |
| Filesystem packs | A pack is published by renaming its fsynced index into place after its fsynced pack file, fsyncing `packs/` after each; a delete of a packed object is one fsynced tombstone line | Nothing partial is ever read: an unpublished pack has no index, and a torn tombstone line is ignored, then cut off under the lock by the next append so it cannot swallow that append's first line. Loose copies and replaced packs are deleted only after the fence, so a reader that listed the old layout still finds every object | A delete that errors after its tombstone was written has deleted; repeating it is a no-op |
| Object store (S3) | One PUT | No partial objects | Same as above |
| Object store packs | A pack is published by uploading its index after the complete pack (a multipart upload is invisible until completed); a delete of a packed object is one tombstone object per pack | Nothing partial is ever read. Loose copies and replaced packs are deleted only after the fence, and readers list `packs/` again on a miss or a missing pack | A delete that errors after its tombstones were written has deleted; repeating it is a no-op |
| `CachedBlobStore` | None (memory) | Gone with the process | It caches copies, so `--cache-bytes` bounds the memory it keeps even when a blob arrives as a slice of a larger buffer (a batch upload's body, ADR 0134). A failed put or read caches nothing; a deleted blob can be served from the cache until evicted, which is harmless because only unreferenced blobs are deleted |

Derived data is only ever missing after a failure, never wrong: a row is
written after the values it is computed from exist, and derivation retries
from whatever rows are present. On Postgres, SQLite and memory a new
changeset's `root_tree`, `generation` and `skiplist` rows, a rebased copy's
link and an imported commit's mapping are written in the changeset's own
atomic call, so a crash never leaves a stored changeset without them; a
backend without that call writes the changeset first and the rows after, and
nothing depends on the difference (ADR 0031). What the stores do not protect is a row or
blob that is damaged at rest. Tree nodes are content addressed and history
packs carry checksums, and both are checked on read; most other derived rows are not (ADR 0021
lists them). `leep-server verify` closes that gap offline by recomputation (ADR 0025). The tests that establish all of this are in ADR 0021; the soak test
(ADR 0022) checks the same properties over hours and a deep history, with
GC and restarts running beside a swarm of agents.

Performance is guarded by counts rather than wall time
([ADR 0081](adr/0081-operation-budgets-and-ratio-bench.md)). Each hot flow
(create, land batch, log, blame, search, upload) has an exact budget of
store calls, and of calls in flight at once overall, per lane and per
concurrent flow, checked in `cargo test` over memory stores
(`leep-derive/src/budget_tests.rs`); a gain of more than 20% must be
written into the budget. On pull requests and on each push to `main` a
`perf` job runs the base's server (the merge base, or on `main` the head the push moved from) and
the change's in turn on one runner and fails on counts
(lands not admitted, 409s, CAS losses, shed reads, pool connections,
statements per land) and on collapses of throughput or p99; a p99 alarm
fails only if one more pair of runs confirms it.

Observability: libraries emit `tracing` events and `metrics` facade calls
(no-ops without a recorder); only `leep-server` installs a recorder and
serves `/metrics` on a separate listener. The git mirror reports on its own:
a `status.json` in its work directory, `leep-git mirror status`, and
`/metrics` and `/status` on its `--listen` address. Land retries, exhaustion and cache
hit ratio are the signals to watch; see [OPERATIONS.md](OPERATIONS.md), and
[RUNBOOKS.md](RUNBOOKS.md) for what to do when each alert fires.

## 10. Security

Authentication is static bearer tokens ([ADR 0007](adr/0007-token-authentication.md)).
`leep-server --tokens-file <PATH>` (or `LEEP_TOKENS_FILE`) loads a JSON file of
`{name, role, hash}` entries, where `hash` is `blake3:<hex>` of the token; the
file is read at startup and on SIGHUP (see Config reload below). Without it,
auth is off and the server warns, and it refuses a non-loopback `--listen`
unless `--insecure-no-auth` is given.
With it, an axum middleware requires `Authorization: Bearer <token>` on every
endpoint except `GET /v1/health`: 401 (with `WWW-Authenticate: Bearer`) when the
token is missing, unknown or past the entry's optional `expires` time, 403
when a `read` token makes a mutating request.
Before any body is read, `leep_server::guard` requires `POST` bodies to be
declared `application/json` and `PUT` bodies `application/octet-stream`
(415; a request with no type is let through when it carries
`Authorization`, for older clients), and, without authentication, refuses
requests with an `Origin` header or a host that is not `localhost`, an IP
address or an `--allow-host` name (403).
`POST /v1/blobs/missing` counts as read because it only queries; it takes at
most 100,000 hashes (the CLI sends 10,000 at a time), and read tokens' bodies are capped at 1 MiB by default. Digests are
compared in constant time, and only the token name is logged. Use
`leep-server gen-token` and `hash-token` to create entries. Terminate TLS in
front of the server; bearer tokens are otherwise visible on the wire.

The CLI reads the token from `--token`, `LEEP_TOKEN`, or `.leep/config.json`.
The CLI retries a rate-limited `GET` (429) a few times, honoring `Retry-After`.

**Delegated identities** ([ADR 0112](adr/0112-delegated-agent-identities.md)).
A token with `"spawn": true` creates child identities, `<parent>/<name>`,
with `POST /v1/agents` or `POST /v1/auth/agent`. Since
[ADR 0119](adr/0119-agent-identities-as-signed-tokens.md) the child is a
signed `leep1.` token (ADR 0117) whose claims carry its grants (role, ref
patterns, path scopes, checks, review, spawn, review_for, expiry), so no
server stores it and every server with the public key accepts it. A
child's grants are never wider than its parent's, and a child of a
tokens-file entry (claim `fr`) is narrowed again by that entry on every
request and stops when the entry is gone, expired or loses `spawn`.
Revocation is the tokens file's `signed.revoked` list; the
`agent_identities` table of migration 0012 is no longer used. Ref patterns are enforced at land, ref CAS and checks post; path
scopes at land and ref CAS, over the changesets created under the
caller's root, so a scope holds for a root and everything it spawns
([ADR 0126](adr/0126-path-scopes-hold-for-a-root.md)). Spawns and revokes are `agent.*` events.

**Signed changesets** ([ADR 0010](adr/0010-signed-changesets.md)). A changeset's
id covers its whole encoding, so a signature cannot live inside it. Ed25519
signatures over `b"leep-changeset-signature-v1\0" ‖ id` are stored as
attestations beside the changeset (derived kind `signature-v1`, one row per
changeset and key), and `Changeset` is unchanged. `leep-server
--signing-keys-file <PATH>` (or `LEEP_SIGNING_KEYS_FILE`) lists trusted keys as
`{name, public_key: "ed25519:<hex>"}`, read at startup and on SIGHUP; signatures by
other keys are refused at `POST /v1/changesets/{id}/signatures` (write token),
and `GET` re-verifies what it lists. `--require-signatures <REF>` (repeatable,
`LEEP_REQUIRE_SIGNATURES`) makes `land` onto that ref fail with 422 unless every
changeset the land adds to the ref, including each unlanded stack entry and
merged side branch, is signed by a trusted key. The policy checks the
originals the client submitted; the rebased copies the server creates carry
no signature of their own and are linked to their originals by a server-written
`rebased-origin-v1` row, which `GET` reports as `via`. The hook is
`leep-derive`'s `LandPolicy`; the key handling lives in `leep-server`. `leep
keygen` and `leep commit --sign` are the client side. Raw ref CAS over HTTP is
gated the same way; the offline git bridge is not, but the git mirror moves
refs only through that gated CAS.

**Review service** ([ADR 0011](adr/0011-review-service.md)). Approvals are
attestations too (derived kind `review-v1`, one row per changeset and reviewer,
`Changeset` unchanged). The auth middleware hands handlers the token's
`Principal`; `POST /v1/changesets/{id}/reviews` records `approve` or `reject`
under the token's name, never a name from the body, and needs authentication.
Ownership is per directory: `OWNERS` files (one name per line, `#` comments,
`noparent`) in the tree, read from the **target ref's head** at check time so a
change cannot grant itself ownership; a path no file covers has no owners and
any one approval satisfies it. The judged paths are the changeset's changes
plus, on a merge, every path where it keeps the first parent's version of a
file a side parent changed since their merge base (dropped changes need an
owner). Per path, an owner's reject blocks,
then a merge-side match (`merge_parent`: the path equals a side parent's and
the first parent left it as it was at their merge base, so taking the side is
what a clean merge does), an enabled auto rule from the
`--review-policy-file` (`comment_only`, `whitespace_only`, `docs_only`; pure
functions in `leep-derive`; never for an `OWNERS` file) or an owner's
approval satisfies it.
`--require-review <REF>` (repeatable, `LEEP_REQUIRE_REVIEW`) and the policy
file's `refs` make `land` onto a ref fail with 422 `changeset X needs review:
path P ...` (`Error::Policy`, ADR 0085; 400 before) unless every changeset it
adds is approved, checked on the originals the client submitted, as for
signatures. Verdicts on a changeset X count for Y when Y names X in
`leep.rebased_from` (a hint, followed to at most 64 candidates) and makes
exactly X's change to every path X needed a reviewer for: same old and new
content and kind, old relative to each one's own first parent
([ADR 0085](adr/0085-review-verdicts-carry-across-identical-rebases.md));
each reviewer's newest review among the candidates that reproduce a path
decides, a reject or withdrawal on a copy is also written on the candidates
whose approval carried to it, and at most 16 candidates with reviews are
compared (with more, none carry). A path whose base moved also counts
when Y's file is exactly the server's own rebase of X's change onto Y's base
(`diffy::merge` as `rebase_as` calls it), or keeps both sides' insertions
where the merge conflicts only between pure insertions at one place
([ADR 0089](adr/0089-review-verdicts-carry-across-client-rebases.md),
`leep_derive::carry`): text only, at most 2 MiB and 10,000 lines a side,
never `OWNERS`, at most 32 merged paths per candidate, each merge computed
once (single-flight, on a blocking thread, at most half the cores at once)
and cached in process by content hash, and never on a strict land ref
(ADR 0066), a path a policy `identical_only_globs` entry matches, or one
where an `OWNERS` file on its walk in the head says `carry identical`
([ADR 0092](adr/0092-identical-only-review-carry.md); each source can only
make a path stricter, and `CarryScope` carries all three, so carrying and
request closing judge alike; taking back ignores them). A squash with a
checked `squash-of-v1` row whose every held changeset passes the land
policy itself is approved on its pending paths as `squash`, unless
someone rejected or withdrew on the squash
([ADR 0129](adr/0129-merges-know-what-a-squash-holds.md), amendment of
2026-12-20; `ReviewService::squash_judged`). `review-status` names the
source in `carried_from` and how in `carried_rule`, and lists the
candidates it compared in `origins`, with why one did not carry, and each
path's effective rule in `carry` (with its source in `carry_source`) and
the `OWNERS` files naming its owners in `owners_files`. It is a second
`LandPolicy`: `Repo::with_land_policy` composes policies (all must pass), and
`check_land` now receives the head so owners and new history agree.
`GET .../review-status?ref=` shows the per-path state (and `on_refs`, the
refs that already hold the changeset), `GET .../reviews` lists verdicts, its
own then those carried to it with `carried_from` (`via` for a rebased copy
whose original's reviews do not carry, ADR 0087), and `leep review ...` and the
`leep_review_status` MCP tool are the clients (`leep review status --wait`
polls `review-status` with backoff; there is no push). A verdict on a changeset
already on a policy ref is stored and answered with `on_refs`; a reject or
withdrawal answers the candidates it was also written on in `taken_back`.

**Review requests and creators** ([ADR 0086](adr/0086-review-requests-and-creators.md)).
A review request is server state, not an attestation: rows of the
`review_requests` and `review_request_reviewers` tables (migration 0008),
written through `MetaStore::put_review_request` and closed by one
conditional update from `open`. `POST /v1/review-requests` opens one for the
token's principal; with no reviewers named, the server asks the owners of
the paths `review-status` still finds pending or rejected on the target ref
(any reviewer when none is owned). Named reviewers must be tokens that may
review, the ref must exist, and a requester may have 100 open requests. `GET /v1/review-requests?reviewer=NAME&open=true` is a reviewer's
inbox. After a land answers `landed`, a spawned task closes the ref's open
requests that the land satisfied (the landed changeset, its stack by the
copies' server-written `rebased-origin-v1` rows, and anything else now on
the head's first-parent chain). It also closes requests whose changeset a
changeset the land added names in `leep.rebased_from` (the added ones run
from the landed changeset down to the head the land moved from, which its
batch hands the task; the task reads that head from the ref log only when
the land does not say: it moved nothing, its commit's outcome was unknown
and the retry found the change on the ref, or its answer was rebuilt from a
land id's record), when that changeset lands the reviewed change (ADR
0085's content rule, with the policy's auto rules and
ADR 0089's rebased and union rules) or the land's token made the request
([ADR 0087](adr/0087-review-requests-close-by-content.md)): the hint picks
what to compare and content decides, so a forged hint closes nothing whose
change did not land. It never changes the ref and its errors are only
logged, so it cannot fail a land. A listing closes what the task missed,
for requests on the page, by a first-parent check against the ref's head
and the content rule over the newest 64 changesets there. Entries carry
`approved_by` and `rejected_by`, the reviewers' own verdicts, read in one
batch per page, and the changeset's first 16 `paths` and how many it
`changed` (ADR 0089). From the same verdicts each entry derives its
`outcome` (`pending`, `approved`, `rejected`) and lists the `verdicts` with
their comments; a verdict never closes a request, which stays `open` until
it lands or is withdrawn ([ADR 0121](adr/0121-review-request-outcome.md)).
An authenticated `POST /v1/changesets` writes a `created-by-v1` row only
in the store write that inserts the changeset
(`put_changeset_with_derived_if_new`), and `GET /v1/changesets/{id}` answers it as `created_by`, so
reviewers see which token made a change even when every agent uses the
same author. `leep review request|inbox|cancel` are the clients.
Requests also leave the inbox without landing
([ADR 0110](adr/0110-review-request-expiry-and-supersede.md)): a new
request closes its requester's open ones for the same ref whose changeset
is on the new one's first-parent chain and that predate the new
changeset's creation (superseded); a listing or read closes one open past
`--review-request-expiry` (3 days; expired). Both are stored as
withdrawals with `landed_as` naming why, so no column changed, and
entries say `closed_reason`. `unanswered=true` leaves out what the
reviewer answered, and `wait=SECS` holds an empty listing until a request
arrives (woken by this process's opens and closes, rechecked every 5 s),
admitted by the events waiter class.
No identity approves or rejects a changeset created by itself, its
ancestor or its descendant identity, nor is asked to review one
([ADR 0113](adr/0113-review-lineage-and-stale-sessions.md)): lineage is
read from delegated names (`<parent>/<name>`, ADR 0112) and the creator from
`created-by-v1`; the review policy's `lineage.siblings` adds siblings.
Refusals are 403 `review_lineage` and name the rule. An idle session quiet
past `--session-stale-after` (2 h) is stale and raises no path notices.

**Check results and known-good refs** ([ADR 0091](adr/0091-known-good-refs-and-check-attestations.md)).
CI posts results to `POST /v1/changesets/{id}/checks` through a token whose
`checks` allow-list names the check; the poster is the token, and the
changeset's creator (by `created-by-v1`, through the rebase chain) is
refused. A pass that completes a policy ref's required checks moves
`green/<ref>` (`Repo::promote_green`) by `cas_ref_logged` with operation
`promote`, only to a changeset on the ref's first-parent chain and only
forward; a lost swap rereads. At startup and on a reload that changed the
checks policy, `Repo::catch_up_green` walks each ref's first-parent chain
down to green and promotes as far as the stored results allow. The
`green/` namespace is the server's (`land` and `cas_ref_checked` refuse to
create or move any `green/` ref with 422 `promotion_only`; deletes only of
ones no policy names), and the checked
ref is protected like a review ref, so it cannot be rewound below green.
Red is derived at read time. `GET /v1/refs/{name}/culprits` walks the ref
log, a page at a time (`limit`, `before`; at most 1,024 entries read to
find `bad`'s land), to list the suspects, the lands in the range
from `good` (default: green) to `bad`. It is never a verdict. Policy
`patterns` (such as `review/*`) give matching refs required checks that
`checks ref` and `checks status` report as missing, without a green ref or
protection. Nothing here is on the land path.

**Request path and limits** ([ADR 0020](adr/0020-request-limits.md)). A
request passes, outermost first, through metrics, tracing, the request timeout,
the global body cap, the config snapshot, authentication (which names the
`Principal`), the body limits and the per-principal limiter, and then the
handler. The body limits are always on: the route's cap (`--max-blob-bytes` for
blob uploads, `--max-json-body-bytes` for the rest; 413) and a share of the
server-wide in-flight byte budget (`BodyBudget`, a semaphore of KiB;
`--max-inflight-bytes`), taken from the declared length, or the route's cap
when there is none, and held until the handler returns (503 when spent). The
limiter is the same axum middleware (`leep_server::limits`) and does nothing
unless the request's config has limits. For a principal with limits it checks the declared body
size, takes a token from the read or write bucket, and `try_acquire`s a
concurrency permit, refusing with 413 or 429 (never queueing). The permit
lives in a guard attached to the response body, so it is released when the body
ends, the client goes away or the timeout drops the request.
Connections are served by `leep_server::conn` on hyper's builders with a timer,
not `axum::serve`: a header-read timeout (also the HTTP/1.1 keep-alive idle
bound), an idle timeout, a cap on open connections, and a body idle timeout.
That last one fails a request body that stalls, closes a socket whose writes
stall, and has a watchdog drop a large response the client stops reading
(an HTTP/2 stream can stall without the socket stalling), so a guard riding
in a response body is released within that bound. Token names bound
the state; in anonymous mode state is keyed by client address in a size-capped
table. State is per process.
Built for search ([ADR 0060](adr/0060-land-admission-and-read-limits.md),
section 1), blame and filtered log ([ADR 0074](adr/0074-blame-and-log-read-permits.md)):
a semaphore per class of expensive read
(`leep_server::read_limits`), one for the whole server whatever the token,
taken with `try_acquire` in a middleware just inside the per-principal
limits, so a refused request reads no store. `--read-concurrency CLASS=N|off`
defaults to half the cores (at least one) for `search`, the cores (at least
two) for `blame`, and twice that for `log_filtered`, which is a log with a
path, `author` or `extra` filter and `last-change`; the middleware tells
them apart from the method, path and query alone. A full class is refused at once with 503 `unavailable`,
`Retry-After` (the class's recent median request time over its permits,
1 to 10 s) and `Leep-Refused: read-class`, so lands and cheap reads keep the
cores on small hosts, and balancers can tell the refusals from failures. As
with the concurrency guard, the permit rides in the response body; a
blame's detached task keeps a clone of it until it ends (ADR 0078). Searches
also share a bound on their metadata reads (`Repo::with_search_pool_permits`,
`--search-pool-permits`, a quarter of the pool by default): `Opener::open`
takes a permit inside the call, under the open-ahead permit it may hold, so
the two semaphores never wait on each other, and searches hold at most half
of the pool. A search gives its permit back while it waits for another
derivation of the same tree, so waiters do not starve other searches, and a
search without a `Leep-Indexing` header gives its class permit back while it
waits for the indexer (`SearchPlace`). The `land_check` class (`POST /v1/land/check`) is on by default with
half the cores. Still proposed: the `diff_large` class, which the flag
parses and accepts only as `off`.

**Config reload** ([ADR 0024](adr/0024-config-reload.md)). The tokens, their
limits, the trusted signing keys, the review service and the composed land
policy form one immutable `RuntimeConfig` (`leep_server::reload`), held in an
`ArcSwap`. SIGHUP re-reads the tokens, signing keys, review policy and checks policy files,
validates all of them with the startup checks, and swaps in the new config
only if every file is good; otherwise the old config stays, an error is logged
and `leep_config_reload_total{result="error"}` counts it. A middleware pins each
request to the config current on arrival, so authentication, limits and
handlers agree and a request in flight finishes under the config it started
with. The land policy is not stored in `Repo`: `land` and raw ref updates run on
a copy of the repo (`Repo::with_land_policy_replaced`) carrying the request's
policy, so one land uses one policy throughout. A new limiter keeps the slot of
every token whose limits did not change. Flags, listeners and stores are not
reloaded.

Planned: OIDC or mTLS, per-path signing policy, team groups
and self-approval rules for reviews. See the roadmap.

## 11. Scaling path

| Stage | Metadata | Blobs | Servers |
|---|---|---|---|
| Laptop / tests | SQLite or memory | filesystem or memory | 1 |
| Team | Postgres | MinIO / S3 | 2–3 behind a load balancer |
| Agent swarm | Postgres with read replicas for derived reads; partition `derived` by kind | S3 + regional cache tier | many stateless servers |
| Scion scale | Distributed SQL (CockroachDB/FoundationDB) behind the same `MetaStore` trait | S3 | many, multi-region |

Moving between stages means swapping a `MetaStore`/`BlobStore`
implementation. Nothing above the traits changes.

**Lands across servers**
([ADR 0056](adr/0056-land-coordinator-per-ref.md)). Group commit batches a
ref's lands only within one process, so from the Team stage on, servers must
not race each other on a hot ref: run them with `--land-coordination on`.
Each ref gets one leader: the server holding its `land` row in `leases`, taken
and renewed with single conditional statements (2 s TTL, renewed every
500 ms, taken over only once the TTL has passed without a renewal). Other
servers forward `POST /v1/land` to the leader's `--advertise-url`, checked
against an allow-list, with the client's own body and token, and never batch
a land themselves while a live lease names another server. A stale or dead
leader costs only time: its swap loses or wins on `cas_ref` like any other.
Throughput per ref stays one leader's; one owner per ref is what later allows
pipelined and parallel replays and a dedicated tier of landing servers for
the agent swarm stage.

**Multiple repositories** (M7, designed in
[ADR 0054](adr/0054-multiple-repositories-per-server.md), not implemented
yet). A server will hold many repositories in one metadata store and one blob
store. Content-addressed objects and the derived kinds that are pure
functions of their key stay shared; refs, the ref log and a few
policy-bearing kinds (`review-v1`, `signature-v1`, the mirror maps) gain a
repository id; membership tables, closed under ancestry, decide which
changesets and blobs a repository can reach, so only entry points are
checked. Today's `/v1` paths keep serving the default repository and every
endpoint is also served under `/v1/repos/{repo}/...`. Authorization becomes a
function of principal and repository behind one `Authorizer` seam, and
`derived` is not partitioned by repository.

**Builds and tests on shared runners** (M8, proposed in
[ADR 0124](adr/0124-builds-and-tests-on-shared-runners.md), not implemented).
Agents keep small sparse checkouts, and shared machines with warm caches build
and test. A `runs` table in the metadata store would be the queue (the events
feed may drop, so it only says when to look), runners would hold each run by
lease, and results of changesets a ref holds would be posted as check results
(ADR 0091). Runners execute code agents wrote, so each job would run in a
sandbox with no token and no route to the server, and could not write to a
cache another run reads. Nothing would be added to the land path.

Storage is the cost that grows fastest with history: every blob and tree
node is stored whole, so imported git/git takes 8.7 GB of objects against a
0.33 GB git pack. ADR 0029 adds packs below `BlobStore`: `leep-server
repack` stores objects as zstd deltas against the previous version of the
same path, with no change to hashes, the API or clients. The filesystem
store has them (the first 3,795 commits of git/git: 91.2 MB loose, a 3.1 MB
pack plus a 0.5 MB index since ADR 0038, against git's 4.4 MB pack), and
so does the object store backend since ADR 0040. Since ADR 0039 the
scheduled repack is incremental (it costs the new history, not all of it)
and backups copy packs as files; incremental repacks of object stores are
next.

## 12. Coordination

Leep's server sees work before it lands, so it can say who is working on
what. That is coordination state ([ADR 0095](adr/0095-coordination-state.md)):
a second kind of mutable state beside refs, behind its own trait,
`CoordStore`, with its own contract (`check_coord_contract`).

- **The land-equivalence rule.** Coordination state never changes a land's
  answer. No land reads it; every coordination write happens after the
  answer it follows is decided; a failure is counted and logged, never
  returned. Dropping every coordination table loses no history and changes
  no land result, ref or ref log entry. A property test runs one random land
  sequence with busy sessions, with none, and with a store that fails every
  call, and requires identical answers. There are no locks: a claim is a
  louder warning, never a gate.
- **Storage.** Migration 0009: `sessions` (one row per repository,
  principal and agent session), `session_paths` (scope, claims and touched
  paths, indexed on `(repo_id, path)` for prefix overlap) and
  `session_beats` (when each was last heard from; `UNLOGGED` on Postgres).
  JSON on the wire, columns at rest, never hashed. A SQL meta store hands
  out its `CoordStore` (`MetaStore::coord_store`) over its data pool, never
  the land or index lanes; `Repo::with_coord` replaces it, and
  `--sessions off` keeps none. Backups leave the session and event tables
  out (notes, below, are kept).
- **Sessions.** Keyed by the token's name and the `agent.session` key the
  agent's changesets already carry. Declared through `POST /v1/sessions`
  (title, approach, task key, scope, claims), or inferred from any created
  changeset carrying `agent.session` (head, base, touched paths, commit
  subject as title, and the target ref the client names in
  `Leep-Target-Ref`), so clients that never declare anything still appear
  and hear of lands.
  A land of a session's head ends it as `landed`. Upserts hold the row's
  lock while they merge, so concurrent commits never lose each other's
  paths. Touched paths are capped at 256, folding the deepest into their
  directories, which still overlap everything below.
- **Liveness.** A request carrying `Leep-Session: KEY` is a heartbeat, held
  in memory and written in batches every 5 s, at most once a minute per
  session. Idle after 10 minutes, expired after 24 hours; the sweep runs
  every minute on every server in bounded, conditional steps and deletes
  ended sessions' paths after a day and the sessions after 30 days.
- **Queries.** `GET /v1/sessions?path=` ("who is working on or near X"):
  sessions with a path equal to X, a directory above it, or below it: one
  range scan plus a probe per ancestor. Also by task key, principal, key and
  state. CLI `leep who`, MCP `leep_who`.
  `leep who` also lists sessions that landed and wait for review, joined
  in the client: the newest 500 landed sessions, then the open review
  requests, matched on the changeset the session landed, whatever ref the
  request is onto.
  Within 2 s, and left out on any failure, so the server is unchanged.
- **Untrusted text.** Titles and approaches are other agents' words, kept
  in an `untrusted` object on the wire and fenced in MCP results under a
  line saying they are data, not instructions.
- **Notices** ([ADR 0096](adr/0096-overlap-notices-and-duplicate-flags.md)).
  Answers to changeset creates, lands, session declarations and listings
  carry at most three notices for the caller's session, highest level
  first: `landed` (a changeset touching its paths landed on its target
  ref since its base, found by walking at most 64 first parents; `by
  task_key` when a session with the same task key landed it),
  `possible_duplicate` (same task key, looked for on every answer, or a
  declared title and approach at least 60% alike by trigrams, or sharing
  at least 3 telling words that are half of the smaller set (`by words`;
  not when each names its own part of the tree, a word matching a
  directory or file of its own paths, that the other never mentions),
  compared on declarations), `claimed`, `same_file`, `in_scope` (one path
  only in a directory the other scoped) and `near` (one
  `CoordStore::near_paths` call: exact probes plus capped range scans on
  `(repo_id, path)`, claims and exact rows first). Each other session is
  one notice at its highest level (a possible duplicate that also claims or
  edits one of my files is two: the duplicate and that), said once per
  session for 30 minutes (per server; forgotten 5 minutes after the server
  ends the session, unless it comes back) unless it comes back higher; a
  crowded path of theirs is one count. `Leep-Notices` picks the lowest level
  (default `same_file`) or `off`; `Leep-Notice-Stops: all` (sent by
  `leep-mcp`) adds every notice that stops a land of the request's own
  files, said before or not, so the MCP pre-flight check never misses one; a
  submit with `stop_on_notices` asks for the same whatever its headers say,
  and a duplicate is said again to a create of the changeset it was said for
  (ADR 0150). They are computed after the answer is decided, each part
  within 150 ms or left out, and never change it; the land answer travels as
  `LandAnswer`, the same object with `notices` beside it. `GET
  /v1/notices` answers only the notices, `GET /v1/sessions/{id}/overlaps`
  everything overlapping a session. The CLI prints them on stderr,
  escaped, each once per working copy (`.leep/notices.json`), never beside
  the rows a command lists, and only those about the command's paths
  (ADR 0096 amendment); MCP appends them, fenced, to every tool result and adds
  `leep_overlaps`. `--notices off` leaves them out of answers. Before
  landing, `leep_commit_and_land` and `leep_resolve_and_land` read the
  notices their create got and stop, unlanded, on one not shown before
  that `Notice::stops_land` says should be read first (a duplicate, a
  claim or another session on a changed file, a land on one since the
  base; never `near`, a scope directory or a related file); a stopped
  changeset lands only with `force`, and a retry reuses it. A create's
  answer carries every notice that stops a land of its files, past the
  cap, and a notice is said again when it comes to stop a file it did not
  before (ADR 0096 amendment).
- **Open review refs on the same files** ([ADR 0140](adr/0140-check-open-refs-when-landing.md)).
  A land on a `review/` ref also names, in at most three `review_ref`
  notices, the other review refs moved in the last 14 days that change its
  files against their fork from the default ref, with who moved them and
  up to five shared paths; no session is needed. Each ref's paths are kept
  per head in a byte-limited memory cache and worked out in the
  background, two at a time and only with a free `log_filtered` permit; a
  land waits at most 50 ms and never changes its answer. Stacked refs, refs
  the default ref holds and refs that moved since are left out, and so is a
  shared file the default ref's head already has as the other ref has it
  (compared after the notices are worked out, at most 64 files per
  answer, each side in one batched read, until 40 ms of the land's 50 ms,
  or 500 ms for the GET; a file not compared counts, and a ref left with
  no file gives its place to the next).
  `GET /v1/refs/{name}/overlaps` answers the same from the cache, and
  `GET /v1/review-refs?path=p` (`leep who <path>`) names the open review
  refs whose cached paths reach `p`, by the same rules but comparing up
  to 1,000 files, counting the refs it could not name (past its limit,
  not reached in 500 ms, or failed) and the large refs whose cut may hide
  files there.
  A ref is held when the default ref's recent line holds every changeset
  of it the default ref lacks as an ancestor by the server's rebased
  copies (walked from the tip, at most 256). A ref whose tip is copied
  there but not all of it (a pick of the top of a stack, or a claim in
  `leep.rebased_from`) is named with `reworked`, and left out of the
  notices only when every changeset of it is there by a row or a claim
  ([ADR 0154](adr/0154-review-refs-landed-as-copies.md)). The line is
  read once per head, up to 1,024 changesets, extended head by head to
  about 4,096, and kept for the last 4 heads.
- **Context packs** ([ADR 0097](adr/0097-context-pack.md)). `POST
  /v1/context {task, paths?, ref?, session?, task_key?, budget_bytes?}`
  answers, with no model, what the server already has on a task: files
  (the request's paths, a literal search for identifiers in the task, files
  that changed with the paths in their newest 200 path-history changesets),
  owners and `carry` directives, the last change per file with its creator
  and model, in-flight work and duplicates (ADR 0096's overlap functions,
  marking nothing said; levels ranked by the request's and the session's
  own paths, work met only on a related file marked `via: related` and
  listed after) and the ref's green, red and suspects touching the
  files. Each section within 1 s and the call within 2 s; a section that
  fails or runs out of time is listed as omitted and the rest still comes.
  Owners and history items each cover every file with the same answer.
  Items carry ids and exact sizes and are cut to the byte budget by
  per-section quotas, each section a ranked prefix; the same request on the
  same state is the same bytes. Agent-written text is under `untrusted`.
  A read token may ask; it takes a `search` read-class permit. MCP
  `leep_task_start` declares the session and answers the pack in one call;
  `leep_context`, `leep_review_request` and `leep_review_inbox` beside it;
  CLI `leep context` and `leep work start`.
- **Notes** ([ADR 0098](adr/0098-notes.md)). Shared memory between
  agents: a gotcha, finding, decision or how-to anchored to a file, a
  directory or a changeset (migration 0010, `notes`). `POST /v1/notes`
  (write token), `GET /v1/notes?path=` (notes on the path and the
  directories above it), `DELETE` to retract, `POST .../report`. The
  writer is the token, and its trust tier (`agent` or `human`) is the
  tokens file's `kind`, fixed at write; endorsement by a human owner is
  columns, not a tier (second change). Text is immutable (an edit
  supersedes) and plain: no controls, separators or bidi controls,
  title 200 bytes, body 4 KiB; at most 200 open notes and 30 an hour per
  principal, exact under a per-principal lock. Agent notes expire after
  90 days, human ones after 365; a report hides an agent note at once;
  `leep-server notes revoke` retracts a principal's notes. Title, body
  and anchor travel only under `untrusted`, fenced in MCP and escaped in
  the CLI; nothing reads a note to decide a land, review or ownership,
  which the land-equivalence test checks with notes written between
  lands. Unlike sessions, notes are backed up. CLI `leep note`, MCP
  `leep_note_add` and `leep_notes`. Readers see each note through one
  function, `Repo::notes_for` (`leep-derive/src/notes_view.rs`), which
  answers both `GET /v1/notes` and the context pack's `notes` section:
  staleness is a tree lookup at the ref's head against the content the
  note was written against (`at_blob`), bounded (32 notes per pack, 100
  per listing page, 8 at once, inside the section bound) and never an
  error (unknown instead: `at_changeset` is no GC root). Only a human
  owner endorses (`POST /v1/notes/{id}/endorse`, CLI `leep note endorse`,
  no MCP tool): a `kind: human` token that may review and that `OWNERS`
  names for the anchor at the default ref's head, never the writer. An
  endorsement gives the note a renewable year and holds only while it is
  fresh (`leep-server notes unendorse` undoes a person's endorsements);
  an owner's report hides a human or endorsed note. In packs notes rank
  endorsed, human, agent, then fresh before stale, nearest anchor, newest;
  stale agent notes are left out, agent notes carry only a title, and
  every word stays under `untrusted` (the pack's last section, fenced in
  MCP).
- **Events** ([ADR 0099](adr/0099-events.md)). An ordered log of
  coordination facts (migration 0011, `events`): `session.started`,
  `session.paths` (the folded path set changed), `session.ended` (landed
  with `landed_as`, from the post-land hook, or abandoned), `ref.landed`
  (every land, with the paths it changed), `note.added`,
  `note.endorsed`, `note.superseded`; `conflict.predicted` is reserved.
  Ids, states and paths only, never agent-written text (paths under
  `untrusted`; a task key as a digest). Hooks push into a per-server
  buffer of 10,000 flushed every 250 ms; a failed append is counted,
  never returned, and the land-equivalence test fails every append. The
  cursor is the store's random epoch and `seq`, sent as `e<epoch>.<seq>`;
  on Postgres each append holds an advisory lock (2 s lock timeout,
  sequence `CACHE 1`) so commit order is `seq` order, and SQLite has one
  writer, so a cursor from one server resumes on any other with no loss
  or duplicate. Kept 24 hours (`--events-retention`), swept as a prefix
  in `seq` order; an older cursor, or one past the newest `seq` (a
  restored store), is 410 `cursor_expired`. `GET /v1/events` long-polls
  (`wait` up to 30 s, 500 events or 256 KiB) or streams (SSE, `id:` the
  cursor, 15 s heartbeat, closed after 10 minutes, `event: reset` for a
  reader 64 events behind); `session=KEY` resolves within the caller's
  principal. One tailer per server fills a ring of 10,000 while it has
  waiters; waiters have their own admission class (10,000 per server, 64
  per principal, 503 `Leep-Refused: events`) instead of the token's
  concurrency permit, taken before any store read. Not backed up. CLI
  `leep watch`; MCP asks for notices on a tool call when an event bore on
  its session, and at least every 30 s.
- **Scale.** Every table is keyed by `repo_id` first (ADR 0054), and
  nothing joins coordination to the land path, so the next steps are a
  separate coordination database and then sharding by path prefix (ADR
  0095, section 9, has the costs).

# 0069. Creates leave their tree nodes out
Status: Accepted
Date: 2026-11-01

## Context
After ADR 0068 the land leader of the 256-agent benchmark (release build,
Postgres, the server on 2 vCPU) is only 50 to 60% busy; the rest of each
agent's cycle is its create and upload. A create rebuilds the directories
on its paths, about ten tree nodes for a change three levels down, and
writes each as a loose file with `sync_all`, plus the shard directory
syncs: 2,000 to 3,000 fsyncs a second on the request path. The nodes are
mostly garbage. A land under load is a rebased copy onto a newer head,
with a different tree that the land batch stores in its pack; the
create's own nodes are referenced only by an unlanded original that
nothing reads again. They were also about 10.8 of the files each land left
behind.

A tree is a pure function of the first parent's tree and the changeset's
`changes` (`root_tree` in ARCHITECTURE §5). The nodes a create writes are
a cache of that function, which only reads of the unlanded changeset
itself use.

## Decision

### 1. A create stores no tree node
With `--lazy-create-trees on` (the default) `POST /v1/changesets` builds
the tree in memory exactly as before: the same validation, the same
delete and file/directory clash errors, the same root hash, which its
`root_tree` row holds. It stores the changeset with its rows as before,
and still flushes every content it names (ADR 0044), but writes none of
the nodes it rewrote. Changesets the server builds (merges, rebased
copies, a land's copies) and imports through the library keep storing
their trees: they are the ref's history, which most reads walk.

A create stores its tree anyway when its first parent's tree is already
`MAX_LAZY_DEPTH` (8) derivations from a stored tree, which bounds what a
read derives (section 3), and when the root it built is already stored
(an identical tree, or a root left by an interrupted write: storing the
tree again makes it whole).

`off` restores the old behaviour. Either setting reads trees written
under the other, so a server may switch at any restart, and the flag
exists to compare the two.

### 2. The invariant
"Every stored changeset's tree is stored" becomes:

> A stored changeset's tree is either **stored whole** (its root node is
> present, and so is every node below it), or its root node is **absent**
> and the tree is its first parent's tree with its `changes` applied, the
> first parent's tree being stored whole or itself derivable this way,
> within `MAX_LAZY_CHAIN` (64) first parents.

"A present root means a whole tree" is what makes absence cheap to detect
(one read of the root) and what every reader below relies on. Writes keep
it:
- A tree written loose writes its root last, after the other nodes are
  written and their shard directories flushed (`put_rescuing_many_loose`),
  so no reordering by the filesystem can leave a root without its nodes:
  an eager create pays a second, small flush for it. A land batch's pack
  is published atomically.
- A tree built on an unstored base (an eager create at the depth bound, a
  copy onto an unstored head, a merge) stores the base's nodes it keeps as
  well (`Repo::unstored_below`), so it is whole. A stored base costs
  nothing extra: one read of its root, which the build reads anyway.
- A land that moves a ref to a changeset itself (a fast-forward, the first
  land on a ref) stages its unstored nodes in the batch, the root in a
  second wave after the rest is durable (`Staging::stage_tree`); on a
  store that packs batches that wave is a second pack, so a batch with a
  fast-forward writes two packs (the nodes, then the roots). A ref's
  head is therefore stored whole after every land, so the fast path's
  read of the head and every trunk walk read stored nodes. Members of a
  fast-forwarded stack below its tip stay unstored, bounded as above, as
  does a changeset a plain ref update (`POST /v1/refs/{name}`, the git
  mirror's imports) points a ref at: readers derive it, at most
  `MAX_LAZY_DEPTH` builds away.
- Nodes a land batch stages are kept in its memo, so a staged node read
  back through the store never enters the cache of stored nodes.

The changeset format, the node format, hashing and every row are
unchanged (FORMATS.md has nothing new); there are only fewer objects.

### 3. Reads derive missing nodes
`Repo::read_tree`, `read_trees` and `read_tree_view` ask
`Repo::lazy_node` when the store lacks a node. It answers from a cache of
derived nodes (16 MiB by default, part of `--derive-cache-bytes`), or
derives the tree of the changeset that holds the node: `root_tree` (and
every batched read of `root_tree` rows that is followed by a tree read)
records root -> changeset in one map, and a derivation records each node
it builds in another, consulted first, so the busy root map never pushes
out a derived tree's nodes. A node no changeset known to hold it was
looked up for is missing, as before. A read of many nodes (a level of a
diff) derives each changeset's tree once for all of them, and a node that
was the cached ancestor a derivation started from, evicted meanwhile, is
found by deriving again from stored trees.

(Amended.) Both maps are bounded, and a changeset's root can stay cached
after the entry of a directory it inherits from an unstored ancestor was
pushed out. Such a node was answered as missing: a soak with small caches
saw a search of an existing changeset return 404. A read that misses a
node of unknown origin now climbs from it through the cached directories
that name it to one whose origin is known, at the latest the root the read
began with, and derives that changeset from stored trees
(`Repo::lost_origin`). It does so only if that changeset's root is
unstored, so a lost node of a stored tree is still reported missing.

`Repo::derive_tree` walks first parents iteratively until a stored tree
(or one derived earlier and still cached), at most `MAX_LAZY_CHAIN`, then
builds each tree up the chain in memory with the create's own code,
reading only stored nodes and the chain's own (never deriving again, so it
never recurses; the stored directories on the changed paths are read a
level at a time in one batched read each, not one by one), and checks
each against its `root_tree` row: a mismatch
is `Storage("corrupt tree of changeset ...")` and is never served. Each
build costs what the create's build cost, without the writes.

Reads never store what they derive. Unlanded changesets are read rarely
(a client inspecting its own work, the slow path of its land), deriving a
few directories is cheaper than the fsyncs storing them would cost, and
storing would turn reads into writes and write the garbage this decision
removes. A land's slow path derives the stack's trees in memory inside
the batch, which costs about the copy's own `apply_changes`: the batch
attempt keeps every node it derived (`NodeMemo`, apart from the nodes it
may treat as stored), so the merge reads the land's tree from there, and
creates keep only the depth of their tree, so that cache is not churned by
every create. Readers do not ask the store for a node known to be
unstored: one derived already, or the root of a tree this process created
without its nodes (`Repo::lazy_first`). The first version asked the store
for every node of the land's tree before falling back to deriving it; on
the filesystem store each miss rescans `packs/`, and that, not the
derivation (about 1 ms), made a slow-path replay take 82 to 93 ms instead
of 2.3 to 4.2 ms in the 256-agent benchmark (20 ms against 2.8 ms in a
30 s local run of the same harness, 3.3 ms against 3.0 ms after).
`a_slow_path_land_stays_off_the_store_and_stores_only_its_paths` checks
that such a land misses the store at most once (for the root, when
another process made the create) and stores only the directories on its
paths. The fast path reads only the head and the land's base, both stored.

(Amended.) A create or `materialize_tree` that stored nodes of unstored
trees forgets them, their origins and cached copies, once they are durable
and, for a create, its changeset row is stored (`LazyTrees::forget_stored`):
it had left them known unstored, so each later storing create on the line
wrote them again and derived their trees again once the cache had dropped
them, and a storing create grew from about 2 s to 43 s on a line of 72
creates without a land. Only the nodes this process wrote, each with
everything below it, are forgotten, so that only they are then asked of the
store: a stored inner node does not vouch for its children (a cut-off
write can leave it without them; only a root is written last), and writing
such a node again is what repairs it.

### 4. Everything else that walks trees
- **GC mark** walks a lazy changeset's derived tree: what it marks is
  what the eager tree marked, plus rows for node hashes that are not
  stored, which are harmless (a row only keeps an object). The contents
  are found either way; condemnation, rescue and collect (ADR 0012, 0059)
  are unchanged, and a node later stored by a fast-forward is written
  through the rescue check, as a create's were.
- **`gc --full --backup-fence`** keeps the trees of tombstoned changesets,
  and with them the contents a backup that copied the changeset needs.
  Once a changeset is deleted its tree no longer derives, so the
  changeset sweep stores the unstored trees of a batch it deletes (one
  pack of nodes, then the roots) before it writes their tombstones; blob
  GC frees them once the fence has passed. This writes in the background
  what the creates no longer write on the request path, and only for
  changesets the sweep deletes.
- **Backups** copy every tree node below a tree node they copied (an
  amendment, after a soak's backup held a root without one of its
  nodes). A tree that was not stored at the metadata snapshot can be
  stored while the blobs are listed, and a listing is not a snapshot:
  it can pass a node's shard before the node is written and reach the
  root's after the root is. `sync_blobs` therefore reads, exactly, each
  directory a copied node names that the destination lacks; children are
  written before their parents, so the source has them.
- **`gc-unreachable`** walks derived nodes for the contents they name and
  counts no tree node for them: an unstored node frees nothing.
- **`verify`** accepts an absent node when the changeset's tree derives
  and matches its row, counts it in `lazy_tree_nodes`, and checks the
  contents below it; a tree that does not derive is `missing_tree`.
  `tree-trigrams-v1` rows of unstored nodes are skipped by verify and
  repair, like rows of collected nodes.
- **`repair rederive root_tree`** recomputes through `RootTree::derive`,
  which stores the tree it builds: storing is always allowed.
- **Pack ordering** for repacks may name unstored nodes; the repack
  ignores hints for objects it does not hold.
- **Clients, the git mirror and MCP** read trees only through the
  changeset endpoints, which derive. `GET /v1/blobs/{hash}` of an unstored
  tree node answers 404: tree nodes were never part of that endpoint's
  contract for clients, and the clients here fetch only file contents.

### 5. Every read of an unstored tree names its changeset (amendment)
The origin maps and the climb through cached directories (section 3) are
caches. Once both have dropped what a read needs, nothing says which
changeset holds a node, and the read answers "not found: tree" for a
changeset that exists. A sweep that emptied the caches before every tree
read found sixteen places that read with nothing else to go on: GET file,
blame, the path log, review owners, creates on an unstored parent, the
history-tree derivations, the bounded search scan, land staging and
replay, the restricted merge, GC mark and sweeps, repack, retention and
verify. The notes paths (a note's anchor, and its staleness at a head and
at its own revision) landed after the sweep and read the same way.

The rule: a read of a tree runs under the changesets whose trees it reads
(`Repo::under(ids, read)`, a task-local list). It is set where a
changeset id is first turned into its root (GET file and tree, a head's
owners, a search's start, a note's anchor), and per step of a walk over
history (blame's batch of steps, the path log and follow per changeset
and first parent). A read under a list that misses a node derives, last,
each changeset on the list whose tree is unstored, each at most once per
read (`Repo::walked_holder`; for a stored one that costs a root read); a
list set inside another adds to it. With a list set, this comes before
the climb through the caches (`Repo::lost_origin`), so a real error
deriving a listed changeset's chain (damage in it) fails the read even
where the climb could have answered from a cache. That is intended: the
caller named that changeset, and its damage is reported, not worked
around. A long list (`gc-unreachable`'s page) can derive several chains
for one miss; the list bounds it. Correctness then rests on the list,
which the caller always has, and not on what the caches still hold. A
task-local is not inherited by `tokio::spawn`: the tasks of a derivation
wave carry it (`wavefront::scoped`), and the two other spawns that read
trees (a search page's walk, a blame's computation) set their own list
inside the task.

- A create builds under its first parent, whose tree it is built on. That
  covers the copies a land or a merge stores. The merges' own reads (a
  rebase, a land's slow replay, `/v1/merge` and the merge scope check)
  read under the changesets they merge and their base.
- A land reads under its batch: each land's replay and the staging of a
  tree it moves the ref to read under the batch's changesets and the head
  the attempt started from, its own first, since `walked_holder` tries
  the list in order and stops at the first that holds the node. The heads
  the batch moves through after that are copies or lands whose trees the
  staging holds, which are not read through the lazy caches. A read that
  misses derives each unstored tree on the list again (the chains last
  one read), so on cold caches a batch of `MAX_BATCH` (64) lazy lands
  can derive up to 64 chains for one lost node; only the lost-origin path
  pays it, and a land's own changeset, first on its list, usually holds
  the node. Storing a
  changeset's unstored tree (the staging, `materialize_tree`, the sweep's
  `store_unstored_trees`) reads under that changeset.
- A derivation reads under the changeset and its parents (the history
  tree compares the two trees).
- `RootTree` is the exception: it reads under its first parent alone,
  replacing whatever the caller reads under. The only tree it reads is the
  parent's, and the changeset itself on the list is harmful: for a node the
  caches lost, `walked_holder` asks for the root of each changeset listed,
  and for the changeset being derived that starts the same derivation again
  in a new wave, which loses the node the same way, without end. Under
  forced lazy creation a backup check hung there. For the caller this means
  only that its own changesets are not searched for a node of the parent's
  tree, which the parent's chain holds anyway; its list is back in force
  when the derivation returns.
- Inside a derivation of root tree rows, deriving an unstored tree can
  need the row of an ancestor that its range did not reach: the range's
  walk down stops at the first present row, so a row missing above a
  present one (a partial repair, an interrupted rederive, a segment this
  process has not loaded) is not in it. `Repo::root_for_lazy` derives such
  a row then, one derivation deeper, inside the one holding the lock; the
  next such row below is one deeper again. This nests over history, on
  the heap (each level a wave of spawned tasks) rather than the call
  stack, so it is bounded: `HELD` lists the kind once more per level, wave
  tasks inherit it, and at `MAX_ROOT_NESTING` (8) levels the read fails
  with an error naming the row and `repair rederive --kind root_tree
  --missing`: a 500, like a missing tree, but one that says what to run. A run
  of missing rows with no present row between them is one level: the
  range takes the whole run. A lazy create stores a tree at least every
  `MAX_LAZY_DEPTH` (8) first parents and a stored tree ends the chain, so
  history written under that bound nests a few levels at most.
- A predecessor read only as a patch base (the search filters of a tree
  are patched on its first parent's, ADR 0094) is not needed for the
  answer: a whole row is always valid. When its tree does not derive (a
  node gone below it, no stored tree within `MAX_LAZY_CHAIN`, or a parent's
  row in a derived segment this process has not loaded yet), a server
  derives the rows whole, counts it in `leep_search_pred_unreadable_total`
  and logs the predecessor's changeset once per searched tree, rather than
  failing the search of a healthy changeset. Any other error (a corrupt
  node, a failing store) fails the derivation as before. Only the node
  read falls back: the predecessor's rows and keyframes are read as
  optional anyway. A test build with the check below on fails instead, so
  that a predecessor read under the wrong list is not hidden behind the
  fallback.
- Maintenance reads under what it walks. GC mark walks each stored
  changeset's tree under that changeset; the roots of deleted changesets
  it still keeps live read under no changeset, as before; a node not found
  there (any NotFound) is skipped and the walk goes on with the rest of
  that tree, recording nothing. The repack's pack-order walk reads each changeset
  under it and its first parent. Retention's walks (content liveness, its
  new heads, the search backfill) read each level once under no
  changeset, which derives any node whose origin the caches still know,
  and read a node whose origin is lost again under the one head that
  reached it first, so a lost node costs one head's derivation, never one
  per head; the backfill derives a directory's filter under that head
  too. `gc-unreachable`'s report reads each page's nodes under the page's
  changesets, their first parents and copies, so a lost node can cost a
  derivation per changeset on the page's list rather than per node. Rows keyed by a tree, not a changeset (verify's
  trigram rows and git tree ids, and `repair rederive`'s trigram rows),
  read under no changeset: a node whose origin the caches lost is derived
  only if the climb through the caches finds a holder, never from a guess
  at one, and a row whose node cannot be read is counted as skipped (in
  verify's report also as `unreachable`, per kind). Verify recomputes
  these rows on the handle that walked the history, whose caches still
  know most origins: at caches a 64th of the default, a lazy history's
  trigram rows are all checked, none skipped
  (`verify_of_a_lazy_history_derives_each_tree_about_once`). A fresh
  handle at the default budget skipped a tenth of them.
- "Under no changeset" is an empty list (`Repo::under_no_changeset`), not
  no list: the check below refuses only a read with no list at all, so an
  empty list is a decision that the read has nothing to name, and it
  passes. Its call sites are the five above (gc's deleted roots,
  retention's first read, verify's two row checks, repair's trigram
  recompute), pinned by a test that fails when the set changes.
- A backup of lazy trees restores whole. A test takes one of lazy history
  (a stack past `MAX_LAZY_DEPTH`, a merge, an unreachable changeset) while
  gc runs between its halves, restores it, and has a fresh handle on the
  restored stores list every file of every changeset and read each
  content blob (`a_backup_of_lazy_trees_restores_every_file`). The handle
  is a plain one; run with `LEEP_TEST_FORGET_LAZY_TREES=1` and
  `LEEP_TEST_REQUIRE_SCOPE=1` it also empties the caches before every
  read and refuses unscoped reads, and with `LEEP_TEST_LAZY_CREATE=1`
  every handle creates lazily. It passed with none of them, with the
  first two, with the third, and with all three.

In a test build, `LEEP_TEST_REQUIRE_SCOPE=1` (or a handle's
`require_scope`) makes a node answered from the lazy caches or derived
while the task reads under no changeset an error, which names the read
(and is printed, since through a server it is a bare 500). It needs no
cache to be emptied at the right moment, so a test that reaches such a
read fails at once. Every place above reads under its changesets, or,
where it has none to name (the five sites under no changeset), under an
empty list on purpose; the check stays off by default because test
helpers still read with no list. `LEEP_TEST_FORGET_LAZY_TREES` empties the caches
before every tree read, which shows a read under the wrong list. Few tests
create lazily, so `LEEP_TEST_LAZY_CREATE=1` makes every handle a test
builds create lazily, including those built with
`with_lazy_create_trees(false)`: with the check on, one run of a crate's
tests names the unscoped reads it reaches. Tests of eager layouts and read
counts fail under it for that reason alone. `scripts/lazy-read-sweep.sh`
sets it too, logging read sites instead of failing them (docs/OPERATIONS.md,
"Lazy-read sweep"). A site the sweep no longer finds has a scope; that the
scope is complete is a matter of reading the code. For the land sites it
was read: `walked_holder` derives each listed changeset's whole unstored
chain, stack members' nodes included, and `reading_under` only extends an
outer list, never narrows it.

Since 2026-12-24 the allow list names no read site left to scope, only
read machinery, reads that are not holes (a caught miss, or a deliberate
read under no changeset) and test helpers. Its last two groups, the
restricted merge and the search filter and git tree id derivations, were
tests calling those reads on bare tree hashes; every server caller already
read under its changesets. The tests now read under theirs. Tests on a
cold handle that refuses unscoped reads (`scope_tests.rs`) cover file
reads, blame, the path log, owners, notes, squash claims, creates, root
rows, the warmer, the bounded search and path log, a fast forward, the
fast and slow replays, a land batch, a strict land that leaves a member
out (`whole_without`), a rebase, a criss-cross merge, the search rows and
the git commit id. The callers they do not cover, among them the
retention backfill, the nightly sweep covers instead.

## Consequences
- A create writes no tree node: on the filesystem store, a create three
  levels down added five tree files before and none now
  (`crates/leep-server/tests/lazy_trees.rs`); the fsyncs on the create
  path are its uploads' and nothing else.
- The first read of an unlanded changeset in a process costs up to
  `MAX_LAZY_DEPTH` in-memory tree builds and a metadata read or two per
  step; later reads hit the cache. A cold walk of a history made only of
  lazy creates (no lands) pays that per changeset.
- Fault sweeps run odd seeds with lazy creates and even seeds without
  (`LEEP_FAULT_LAZY=on|off` forces one mode); the crash e2e runs the
  server in either mode through `LEEP_LAZY_CREATE_TREES`.
- Metrics: `leep_create_lazy_trees_total`,
  `leep_lazy_tree_derivations_total`, `leep_lazy_tree_derive_seconds`,
  `leep_lazy_tree_materialized_total`.
- A fault or crash between a tree's nodes and its root leaves nodes no
  stored root names, as an interrupted create always could; GC collects
  them.
- Tools that read tree nodes straight from the blob store by hash, without
  a changeset, no longer find an unlanded changeset's nodes. Every such
  tool in this repository was changed or already tolerates it (above).

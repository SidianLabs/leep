# 0129. Merges know what a squash holds
Status: Proposed
Date: 2026-12-17

Would amend [0071](0071-criss-cross-merges-check-every-base.md); the sentences
that change are under "What changes in ADR 0071". Both parts are built
("What is built", below); merges count the rows once a store's
`squash-held-complete-v1` marker is set (the amendment of 2026-12-19).

## Context
`leep land --squash` lands a review ref's tip T as one new changeset S. S has
T's tree, but its only parent is P, where the branch left the trunk. The CLI
prints which ref and tip S came from; the server does not record it.

A branch stacked on T, or on an earlier tip T0, then merges the trunk. The
merge base is P, so every file the first branch changed was changed on both
sides. Where the second branch edited such a file too, or the first got fixes
after T0, the merge can conflict although nobody disagrees.

Leep's own agents work in stacks, and on 2026-12-17 they hit this six times.
In one case the merge reported no conflict and kept two copies of an added
test: both sides held the same block, and a text merge against P took both.

## Decision
**A row `squash-of-v1` records what a squash holds.** Key: the changeset id of
S. Value: postcard `SquashOf { tip, holds }`. `tip` is T. `holds` lists T and
its ancestors that P lacks, newest first, and the ids in the rows of any
squashes among them.

**A changeset gets its row in the write that first stores it, or never.** The
row is in the same store write as the changeset, as `created-by-v1` is
([0086](0086-review-requests-and-creators.md)), and only if that write inserts it. A
changeset already stored never gets one, and its row never changes while it is
stored. A row that the inserting write finds was left by a deleted changeset
(a sweep from before this kind existed leaves it), and that write replaces it.
There is no backfill and no operator command that adds rows.

**The client claims, the server checks.** `POST /v1/changesets` gains the query
parameter `squash_of=T`, which `leep land --squash` sends when it makes S. The
body stays the bare changeset. The server first rescues T, as a merge rescues
its parents, so a sweep cannot remove T between the check and the write. Then
it checks that S and T have the same root tree and that S's only parent is an
ancestor of T. A claim that fails is a 400 and stores nothing but that rescue:
T stays rescued as after any create that names it. So is one whose
`holds` would pass 1,000 ids: a shortened list would bring P back as the base
without a word. The CLI then makes S without the claim and says so.

**A rebased copy gets its own row.** When a land rebases S, the copy is stored
with a row of the same value, in the land batch's store write and under the
same rule (`put_changesets_with_derived_if_new`), in the batch as in the
single write.

**Merge bases use the rows.** For `merge_bases(a, b)`, take the changesets that
only one side holds, and read their rows. An id in such a row counts as a
common ancestor if the other side's history really holds it. The bases are the
best of these and of the real common ancestors. One is dropped if it is behind
another: in its history, or in the row of a squash in its history. For the
stacked branch and the trunk the base is T or T0.

The base is never the landed copy of S when the stack does not hold S. The
copy's tree also holds what others landed in between, and against it the
stacked branch would seem to delete their work. A stack that merged the trunk
after S landed does hold S, and S is then the right base.

**Past its limit the merge is refused.** If the walk over the changesets that
only one side holds stops at its limit, the merge fails with an error that
names the way out: merge an older changeset of the trunk first. It does not go
back to P. The limit comes from the measurement below and is at least 10,000.

**Nothing else changes.** `is_ancestor`, `merge_base` (which `--squash` uses to
find P), land, the log, blame and gc keep the history as it is. The server's
merge, the review rules that judge a merge and the path-scope check
([0126](0126-path-scopes-hold-for-a-root.md)) all call `merge_bases`, so they
agree on what a clean merge is.

## Why the bases of a merge never change
Reviews and path scopes judge a merge long after it was made, so its bases must
stay what they were.

- **No merge of S can exist before its row.** A merge names S as a parent, so S
  was stored first, and its row with it.
- **No row comes later.** There is no backfill of `squash-of-v1`. Rows
  count in merges from the moment the marker is set, once per store, as an
  upgrade changes merges once.
- **T may be gone.** The bases are worked out from the row alone, never from
  whether T still exists. An id in the row counts only if the other side's
  history holds it, and then it exists, because a history is kept whole. A
  branch stacked on T keeps T itself alive. A branch on T0 gets T0, with or
  without T. If the other side holds none of the ids, the row adds nothing,
  again with or without T.
- **Two servers of this version cannot disagree.** The answer depends on
  immutable changesets and on rows that are stored with them.
- **The cache of clean merges stays right.** `clean_merges` keeps only the
  answer "clean" for a merge and a set of scopes, in memory. A fresh check
  reads the same parents and the same rows, so it gives the same answer.

A row that is lost breaks this. Dropping the kind is therefore refused, backup
and restore carry it, and verify reports a row that does not decode. A missing
row cannot be told from a squash that never had one.

## What is built
- The first part: the `squash-of-v1` row, its encoding and the `squash_of=T`
  claim on `POST /v1/changesets`, checked as above; the answer's
  `squash_of` field; `leep land --squash` sending the claim, and saying on
  stderr when the server did not keep it; the copy's row in a land, in the
  single and the batch store write, on SQLite, Postgres and the memory
  store; the registrations under "Consequences", and `verify`'s checks.
- The second part: `merge_bases` counting the rows, as "How `merge_bases`
  gets there" says; the `squash-held-v1` row, its marker and
  `index-squash-holds` (the amendment of 2026-12-19).

Not built: the mirror's use of the row.

## What changes in ADR 0071
- "`Repo::merge_bases(a, b)` returns every best common ancestor, `merge_base`'s
  answer first." becomes: "`Repo::merge_bases(a, b)` returns every best common
  ancestor, counting what squashes hold (ADR 0129), newest first. Where no
  squash row applies, `merge_base`'s answer is first."
- "It costs nothing extra in the common case: if one side has no ancestor below
  `merge_base` that `merge_base` lacks (`side_is_clear`, up to 10,000
  changesets per side), that base is the only one." gets the addition: "Then
  the walk of that side is all it holds alone, and the rows of what it
  walked, both ways, give the bases squashes add."
- "The merge is made against the first base exactly as before." becomes: "The
  merge is made against the first base."
- "The API shape is unchanged; `GET /v1/merge-base` still answers one base."
  gets the addition: "It answers the newest common ancestor in the recorded
  history. For a branch stacked on a squashed tip that is P, and not the base
  `POST /v1/merge` uses."

The amendment of 2026-12-13 (a virtual base) applies to the new bases
unchanged.

## How `merge_bases` gets there
1. `merge_base`'s answer B. If it is one of the sides, it is the only base.
2. If the store's marker is not set, the merge is the one of before: the
   shortcut, else the paint-down walk.
3. The shortcut, shorter side first: if the walk of one side t (up to 10,000
   changesets) shows nothing behind B that B lacks, the walked set W is all
   that t holds and the other side o does not. B is then the only common
   head, and the extras come from W alone:
   - the `squash-of-v1` rows of W's ids: an id x such a row names counts if
     o holds it and t does not (two ancestry tests);
   - the `squash-held-v1` rows of W's ids: x in W counts if one of the
     squashes its row names, whose own row does name x, is held by o and
     not by t.
4. Neither side clear: the paint-down walk of both, as before, with no
   limit; its two one-sided sets are complete, and the `squash-of-v1` rows
   of each, matched against the other set, give the extras.
5. Of B, the other common heads and the extras, those behind another are
   dropped: in its history (asked only of a newer one), or named by a
   squash in its history. The squashes that name a candidate come from its
   `squash-held-v1` row, so a squash anywhere behind another base is seen,
   not only one among the bases. This applies to the common heads of step
   4 too, with or without extras. At least one base is always kept.

**Why one side is enough.** An extra is a pair: a squash S that one side
alone holds, and an x in S's row that the other side alone holds. In step
3, either S is on t's side, then S is in W and its row is read, or x is,
then x is in W and its reverse row names S. A pair with neither in W would
need both on o's side, which the rule excludes. The reverse row is
complete for every squash stored after the marker (written before S) and
for every one before it (`index-squash-holds` adds them before it sets the
marker); an entry for a squash that was never stored or was swept is
skipped by the check of S's own row.

**What it costs.** A merge of a short branch far behind the trunk reads
what it read before, the marker, and one batched read each of the branch's
`squash-of-v1` and `squash-held-v1` rows (`merge_far_behind_budget`: 22 calls
before, 25 now). The trunk is never walked for the rows. The ids the rows
name are checked for being stored, and their generations and skiplists
read, in batches of 256; each then costs one ancestry test against the
other side, and one against B if it does not rank above B. Step 5 tests
each candidate only against the bases kept so far, which are few, and
"behind" is transitive for true rows, so that is enough. Its ancestry tests
ride skiplists already read. A branch stacked on the tip of a review ref of
999 changesets, merging the trunk that took its squash, has 999 extras and
makes 37 metadata calls (`merge_over_squash_budget`; 9,896 when every test
read its own skiplists).

**Collected changesets.** An id a row names, or a squash a reverse row
names, that is no longer stored is in no stored history, since a history is
kept whole, so it adds nothing and is never asked for its generation. The
answer is the same on a new process as on one that remembers the
generations of collected changesets.

## Alternatives
- **The row written at land.** The first version of this ADR. A merge of S
  made before S lands would then change its bases when the row arrives.
- **Rows for older squashes,** found by comparing trees. The same fault: merges
  of them exist already.
- **A key in `extra` on S.** It would travel through the git mirror and an
  export. But it is a claim by a client inside hashed content, and every reader
  would have to check it. A row is checked once, by the server.
- **T as a second parent of S.** Git's answer. The trunk would no longer be a
  line of single changes, which is the reason to squash.
- **A client command, `leep restack`.** The server would still judge the result
  against P, so a correct merge would look edited by hand.
- **Merging the landed review ref first, then the trunk.** It works today in
  some cases and helped once. It needs the ref to exist, and the second merge
  still has P as its base.

## Consequences
- **What a claim costs.** Two root trees and one ancestry test, then a walk
  over the changesets T holds that P lacks, at most 1,000: for each, its
  generation, its parents and one ancestry test against P, each one or more
  store reads; then one batched read of their rows. A create without a claim
  costs nothing more. The walk is not batched; a claim near the limit makes
  some thousands of reads, once, when the squash is made.
- **Limits.** These merge as today:
  - squashes that landed before this, or that a client or server without it
    made;
  - a plain land that the server rebased, for a branch stacked on the original.
    `rebased-origin-v1` links the two, but the copy does not have its
    original's tree;
  - two sides that each hold a squash of T while neither holds T.
- **What a backfill could reach.** For squashes landed before the upgrade,
  and squashes made without a claim, on this store, T can usually be found
  again: the ref log holds the review ref's tip when S landed, and the
  claim's own checks (the same root tree, S's parent an ancestor of T) tell
  a right guess from a wrong one. A row added later changes the bases of
  merges already made and judged, which "No row comes later" rules out, so
  such a backfill needs its own ADR that says which past merges it changes.
  History that came through the git mirror or an export cannot be reached:
  T never left the server, unless the review branch was imported with it,
  and then the same checks apply.
- **Finding the squash that holds a changeset** (a land that replays work
  built on a squashed ref's commits, and merges, so that they need not walk
  both sides) needs a row keyed by the held changeset, not anything more on
  this one. That kind, `squash-held-v1`, is a pure function of the
  `squash-of-v1` rows; the amendment of 2026-12-19 below says when it is
  written and why no merge base depends on whether it is complete.
- **A row left by a deleted changeset.** A sweep from before this kind
  existed deletes S and leaves its row. If S is stored again without a claim,
  nothing replaces the row, so S has a row although this write made no
  claim. The row is still true: S's id fixes its tree and parent, the claim
  was checked against those, and T's history does not change. `verify` does
  not report it; it checks that a row decodes, lists T first, has no id
  twice and stays within the limit, not which write made it. A reader of the
  rows (merge bases, or finding the squash that holds a changeset) gets a
  true answer from it, as from any row; only a reader that took a row as
  proof that this store write carried a claim would be wrong, and none
  does. If T was collected meanwhile, that is the case "T may be gone"
  above.
- **Who may read a claim's ids.** The claim is checked, and its row read,
  without a principal: every reader of the store may read every changeset.
  [0130](0130-private-review-refs.md) (private review refs) must revisit
  both before a squash of a private ref may carry a row.
- Deleting a landed review ref lets T be collected. The row keeps no changeset
  alive and does not need to.
- The row does not travel through the git mirror or an export. A store rebuilt
  from git merges as today.
- If S was reverted on the trunk, a stacked branch that merges the trunk takes
  the revert without a conflict, as in git after a real merge. The merge
  report should name it.
- Where the stacked branch merged the trunk before S landed, there can still be
  two bases. ADR 0071's rules apply then, and a file that both branches edited
  can still conflict.
- The git mirror's `landed_elsewhere` could read the same row to see that a
  squashed review ref has landed. Today the mirror closes the pull request of
  such a ref as "deleted without landing".
- **Registrations.** `PER_CHANGESET_KINDS` in `gc_unreachable.rs`, so that a
  sweep takes the row with its changeset; a `KindInfo` in `integrity/kinds.rs`,
  an attestation like `created-by-v1`, neither rederived nor dropped
  (`Rederive::No`, `DropPolicy::Refused`); a row in `docs/FORMATS.md` beside
  `rebased-origin-v1`. `squash-held-v1` and its marker are registered the same
  way, but not in `PER_CHANGESET_KINDS` (the amendment below).

## Compatibility
- An old client sends no claim. An old server ignores the parameter and stores
  S without a row, for good. The answer to a create therefore names the claim
  it kept, in a new optional field, and the CLI says when the field is missing.
- **An old server on the same store** ignores rows and works with P, for its
  own merges and for those it judges. That is the fault of today, not a new
  one. It can refuse a merge that a new server made, in the path-scope check or
  in review. It can also miss a dropped change that a new server sees: the
  trunk put a file back as it was before the squash, and the merge kept the
  branch's version. It misses that today too.
- In the other direction, a new server can judge a merge that an old one made
  as written by hand. Making the merge again settles it.
- **Rule for operators:** upgrade every server of a store before the first
  claim is sent. This ADR proposes no store feature
  ([0055](0055-store-format-features.md)) for it, because an old
  server accepts nothing that it does not accept today.
- An old server's sweep leaves the row of a changeset it deletes. The orphan is
  harmless: it is a function of the changeset's content and T's. An old
  `verify` checks the kinds it knows and does not look at this one.

## What a replay showed
The prototype redid 15 recorded merges of 2026-12-17 whose base the rule
changes, with Leep's own merge code.

| | without rows | with rows |
|---|---|---|
| merges that conflict | 10 of 15, in 26 files | 0 |
| the silent second copy of a test | made again | gone |

With the rows, 13 of the 15 trees equal the ones committed by hand. The other
two differ from the committed tree only in what that one should not have held:
the second copy of the test, and two `.orig` files.

It does not show: the check of a claim at create, since the rows were written
directly; merges whose rule gives two bases; squashes inside squashes; the cost
on a long trunk.

## Before this is accepted
- Test a squash the server rebased and check that the others' work survives;
  also a false claim, a reverted squash, a collected T, a branch on an earlier
  tip, a squash inside a squash, and three stacked branches landed in order.
- Test that a changeset stored without a claim never gets a row, in a create
  and in a land batch.
- Measure merges on a trunk of 10,000 squashes. A merge reads no row of the
  trunk's squashes unless neither side is clear; then it reads the rows of
  both one-sided sets, which the walk of before listed anyway.

## Amendment (2026-12-19): the row keyed by the held changeset
**Why.** With `squash-of-v1` rows alone, a merge has to know every
changeset only one side holds, on both sides, where `merge_base`'s shortcut
walked only the shorter side. A trunk far ahead of a branch then costs a
walk of the trunk's whole one-sided set on every merge; the first version
of the second part did that, and refused merges past 100,000 changesets.
The reverse row lets a merge walk one side only, and also finds a squash
behind a base, which the forward rows of the bases do not.

**The row.** `squash-held-v1`, keyed by a changeset x that some squash holds,
value `SquashHeld { squashes }`: every squash whose `squash-of-v1` row names
x, sorted by id, without repeats (`docs/FORMATS.md`).

**When it is written.** Before S's own store write, for a claim and for a
land's copy of S (in a land batch, in the staging flush, before the batch's
one store write), a compare-and-swap of each held id's row that lacks S:
one batched read of the rows first, then the swaps in batches of 256, one
`MetaStore::cas_derived_many` call each, one at a time. Each swap in a
batch is atomic on its own row, and the call says which ones took, so only
the rows that lost are read again, in one batched read, and swapped again
in the next round. A write that fails after its appends leaves entries
naming a squash that is not stored; a land retried makes the same copy, so
the entry becomes true. An entry is never removed. A row whose swap lost
in 64 rounds in a row fails the write with a conflict rather than spin.
The cost is on the write path: a squash of the most a row holds, 1,000
changesets, makes 4 batched reads and 4 batched swaps in its create, and
the same in a land batch's flush, on the land lane, against the 2 of a
squash of a short review ref. Before the batched swap it made one swap per
held id, 4 at a time: about 250 round trips more for such a land on
Postgres. On Postgres a batch is one statement: the rows swapped from a
value are locked in key order first, then the rows swapped from none are
inserted in key order, so two batches of swaps sharing rows wait for each
other instead of deadlocking. No other batched write takes `squash-held-v1`
rows; were one to deadlock with a batch, the batch wrote nothing and
answers every swap lost, and the round is tried again. On SQLite it is one
`BEGIN IMMEDIATE` transaction.

**A row that does not decode** is replaced, by the next append to it, with
a row naming only the squash appended. Its other entries are lost until
`index-squash-holds` runs again, which rebuilds them from the
`squash-of-v1` rows; the server logs a warning and counts
`leep_squash_held_undecodable_total` when it replaces one, and `verify
--full` reports each lost entry as `missing_squash_held`.

**Stale entries.** An entry naming a squash whose `squash-of-v1` row is
missing, or does not name the key, is stale. A reader checks the squash's
row before it counts the entry, so a stale entry costs a read and changes no
answer. `verify` counts it as skipped, never as damage. That includes an
entry naming a live squash whose row does not name the key: no writer makes
one, readers ignore it, and nothing rewrites entries one by one, so it is
counted rather than reported. Rows decode as every postcard row of the
store does, ignoring bytes after the value.

**GC.** The sweep does not delete `squash-held-v1` rows, neither with S nor
with x. Deleting the row with S would need a read-modify-write of every row
S names inside the sweep, for no gain over the stale rule. Deleting it with
x is wrong: S can outlive x (T may be gone, above), and if x is stored again
later, by a push of the same content, its row must still name S, or merges
would answer differently for the same history. What stays is at most one
entry per id a swept squash held.

**The marker.** `leep-server index-squash-holds` adds the entries for every
existing `squash-of-v1` row, in pages, then sets `squash-held-complete-v1`.
Running it again adds nothing and rewrites a row that does not decode or is
out of order. `--undo` takes the marker away. The marker is the switch:
until it is set no squash row counts in a merge, and merges are the merges
of before, at the same cost; after it, both rows count. A merge made
before the marker and judged after it is judged by the bases that count
then, as after any upgrade that changes merges (Compatibility); making
the merge again settles it.

**Older servers.** A server of the first part alone writes `squash-of-v1`
rows without entries, and one older still writes neither. Neither can do
harm before the marker: no squash row counts then. After it, a squash
stored by such a server has a row without entries: `verify --full` reports
`missing_squash_held`, and `index-squash-holds` run again repairs it. That
is why the marker waits until every server of the store writes the
entries.

**Land is unchanged.** `land` compares the review ref's base with
`merge_base` only to check the base it expects; it reads no squash rows and
no reverse rows. Only merges (`POST /v1/merge` and other server merges,
review rules on merges and the path-scope check) use `merge_bases`.

## Amendment (2026-12-20): a squash of a reviewed branch is approved by its reviews
The flow the CLI documents is `leep review request`, `leep review approve`
(which approves every changeset of the branch, ADR 0011), then
`leep land --squash`. The squash S is a new changeset that no reviewer has
named, and no carry of ADR 0085, 0089 or 0092 reaches it: it does not name
the changesets it replaces, and a path two of them changed is not any one
of their changes. So every reviewed branch needed a second round on S.

**The rule.** On a ref that requires reviews, a path of S that its own
reviews and carries leave pending is approved, as `squash` with
`carried_from` the tip T, when all of these hold:

- S has a `squash-of-v1` row. Only a checked claim writes one (above), so
  the row cannot be forged or added later.
- Checked again at judgement time: S has one parent P, P is in T's history
  and is not T, and S's root tree is T's. Then S changes exactly what the
  changesets landing T on P would add change together, nothing more: those
  are T and its ancestors that P lacks, walked again from the history, not
  read from `holds` (which also lists the contents of squashes among them).
  A rebased copy of S passes only if its new parent is in T's history; a
  copy onto a head that T lacks fails, because its tree would also undo
  that head's changes.
- There are at most 64 of those changesets, and each of them passes the
  land policy for this ref: it has no bad `OWNERS` line, its origins can be
  read, and it has no pending or rejected path, judged as a land of the
  branch itself would judge it, with the same head's owners, carries,
  identical-only rules and lineage rules (ADR 0113), for its own creator.
- No path of S is rejected, and nobody has rejected or withdrawn on S
  itself. A reviewer's verdict on S always wins over their verdicts on the
  branch.

The land check and `review-status?ref=` use the same rule, so a squash
that the status calls approved lands. The status also names T among the
origins, with `carried: true`.

**Why this is no weaker than landing the branch.** Landing T as a stack
needs the same changesets to pass the same judgement, and puts the same
tree on the ref. S differs only in history: one changeset where the stack
had several. Who made S does not matter, because the claim fixes S's
content to T's tree. A squasher cannot add a byte that the branch's
reviews did not cover. `OWNERS` changes in the branch are judged under the
head's owners, as in any land.

**What it does not do.** A squash sent without a claim (an older CLI, or a
claim the server refused) is judged on its own reviews, as before. Review
requests on T still close by the content rules of ADR 0087. They do not
close because S landed, since S is not a carry of T. The CLI's squash
stays one changeset with no `leep.rebased_from`.

## Amendment (2026-12-23): stacked branches the rows do not reach

The rule for a merge's bases does not change. What changes is how the CLI
treats a branch stacked on a squashed review ref where the bases above are
not used, since a merge against the plain base there drops, without a
conflict, a commit of the branch that undoes part of the squashed ref.

- `GET /v1/merge-base?...&squashes=1` adds three fields, all
  `#[serde(default)]` and left out when empty: `bases` (what
  `merge_bases` answers), `squash` (a squash whose `squash-held-v1` row
  names the one counted base, when it differs from `base`, and which is in
  either side's history above the plain base; at most 64 of the row's
  squashes are tried, each one row read and up to two ancestry tests. The
  row is in id order, so they are the first 64 by id, not the newest; only
  the squash named in the answer, and in `leep land --squash`'s refusal,
  depends on that, not the bases) and
  `squashes_counted` (whether the marker is set). Without the parameter
  the answer, and its cost, are what they were; `leep status` and `leep
  review` do not send it. If counting fails, the plain base still answers
  and the three are left out. `base` stays the plain answer, so older
  clients read what they read before, and an older server ignores the
  parameter.
- `leep land --squash` keeps working from the plain base, and refuses
  (exit 5) when `bases` is one changeset other than `base`: it names the
  squash and says to merge the target first. A merge then counts the
  squash and is right.
- Where no row counts (no claim was recorded, or the marker is not set),
  `leep merge` and `leep land --squash` look for the one sign the client
  can see: a changeset M on the target since the plain base P with the
  root tree of a commit C of the branch since P. Each path P to C changed
  is merged twice, against P and against C, with the kind and content
  rules of the server's merge and its own line merge, which moves to
  `leep_core::text_merge` for this so the two cannot drift. A clean merge
  against P that gives another file than the one against C (or a conflict
  against C) stops the command before it changes anything;
  `--against-old-base` goes on. The texts are priced with the server's
  price (`merge_cost`, moved beside the merge), within one budget for the
  whole check; a path past it is not compared, and that stops too. When
  the target holds the whole branch (C is its tip), it depends on the
  server. One that counts squashes gives C as the base: `leep merge` is
  right, `leep land --squash` refuses as for any squash below, and after
  the merge nothing is left to land; `--against-old-base` lands the branch
  again on purpose. On one that does not count them, `leep land --squash`
  passes, since landing the branch again is what it asks for, and `leep
  merge` runs the rule: against P it would bring back what the target
  reverted since. This is a check in the client only:
  `MergeRequest` and the server's merge are as before.
- What the client cannot see: a squashed ref that got more commits after
  the branch started leaves no equal tree. A merge against P can then lose
  a change without a conflict and without a warning. Copying the branch's
  own commits onto a new ref is the safe way whenever the lower ref has
  been squashed.

## Amendment (2026-12-25): what a merge over a squash says afterwards

The bases stay as they are. `merge_bases` changes nothing. No row and no
base is inferred from equal trees. What changes is what the client says
after a merge or a squash, from requests it already makes:

- When a merge counted a squash (`bases` is one changeset other than
  `base`, and `squash` names it), `leep merge` reads the other side's last
  200 changesets (`GET /v1/log`) and looks for a standing revert of that
  squash by `leep.revert_of`, with ADR 0135's rules. When it finds one, and
  this side does not hold it (one more merge-base, a plain one), the merged
  files do not hold the squash's changes. Against the plain base they
  would have stayed. Neither result is silently right, so the merge
  finishes and names the squash, the revert and `leep revert ID`. The note
  says only what the merged files lack, not that the merge took the changes
  out: this side may have undone them itself, and a search for its own
  reverts would never be complete. A conflicted merge says the result will
  lack them, and that the revert works once the merge is committed. A merge
  can be undone, so a stop would only need a flag to get past it. The
  server names one squash per merge, so the note does not read as if it
  were the only one.
- When a merge conflicts and `squashes_counted` is false, one line says the
  server's merges do not count squashes yet.
- `leep land --squash`, when `squashes_counted` is true and the squash
  holds more than one changeset, reads `GET /v1/refs` once. For each
  review ref other than the branch whose head is among the changesets
  landed, it makes one `merge-base?squashes=1` of that head and the
  target's head, at most 8 such refs. The ref's changesets in the range,
  less the counted base's history (what landed as its squash), are named:
  work the lower ref got after it landed, or the part that did not land.
  Without that request the list would name the lower ref's landed commits,
  whose ids are not on the target. A ref whose head is not in the range is
  not found, so the note never says that nothing else is another ref's.
  The land goes on in every case. A failed refs list is said only in
  `--json`; a failed lookup for a ref that was found gets a line.
- All the lookups of one command share one limit of 5 seconds, sent once
  each like the review-overlap lookups. A lookup past the limit counts as
  failed, so on a hung server the notes add at most 5 seconds to a command,
  not the client's 300 s per request. The merge request itself and the
  reads a squash needs keep their own, longer limits.

No `/v1` field changes. The new `--json` fields are the CLI's own.

## Amendment (2026-12-25): a new store

A new operator had to run `leep-server index-squash-holds` once on a store
with nothing in it, or merges did not count squashes. A store with nothing
in it has no squash rows to index, so the step only set the marker.

**Decision.** A server that starts on a new store sets
`squash-held-complete-v1` itself. A new store has no changesets, no refs
and no ref log entries (`leep_core::squash_of::is_new_store`); derived rows
do not count, so the marker a server sets does not make the store old. A
store that held anything before is never marked at start: its older squash
rows may lack their entries, and `index-squash-holds` is still what checks
that and sets the marker. The step stays, and running it on a marked store
adds nothing.

**The order.** At start, before the server takes requests
(`Repo::mark_new_store_squash_held`):

1. If the marker is set, nothing is done.
2. If the store is not new, nothing is done (the marker is read once more,
   so a server that started at the same moment and marked it is reported as
   such).
3. Every `squash-of-v1` row is given its entries.
4. The marker is set.
5. Every `squash-of-v1` row is given its entries again.

A squash can arrive between step 2 and step 4, from another server of the
store. A server with this ADR writes the entries before it stores the
squash (`append_squash_held`), marker or not, so its squash is indexed
whenever it lands. A server older than the first part of this ADR writes a
row without entries: if the row was stored before step 3 lists, step 3
indexes it; if it was stored before step 4, step 5 does. Only a row stored
by such a server after step 5 has started listing is left without entries,
and that is the case the marker already rules out on any store: the marker
waits until every server of the store writes the entries ("Older servers"
above). On a new store that means: do not start an older server on it, and
if one must run, run `index-squash-holds --undo` first. `verify --full`
reports such a row as `missing_squash_held`, and `index-squash-holds`
repairs it.

**Two servers starting at once** both pass step 2 and both run steps 3 to
5. The marker is a plain put of one fixed value, so both writes leave the
same row, and each server's step 5 indexes what landed before it. A
server whose step 1 sees the marker set does nothing.

**Imports.** `leep import` (leep-git) and the git mirror store changesets
and move refs but write no `squash-of-v1` rows: only a server land with
`--squash` writes them. A store filled by an import has no squash rows for
the marker to call indexed, and a squash landed after it is indexed by the
land. An import into a store no server has started on makes it not new, so
the first server does not mark it; `index-squash-holds` then finds no rows
and sets the marker in one pass.

**Restore.** `leep-server restore` (`import_snapshot`) refuses a store that is in use.
The marker row is left out of that test, so a restore into a store a server
has started on (and marked) still needs no `--force`. Before it copies the
snapshot, the restore deletes that row, so the store has the marker after
the restore only if the snapshot had it, and the snapshot's row does not
collide with it. A snapshot of a store from before the marker thus comes
back unmarked, as it was, and `index-squash-holds` indexes its squashes.

A server can start on the store while a restore runs. If it could set
the marker before the restore commits, the store would end with the marker
and the snapshot's squashes without entries, the one state the marker must
never cover. The restore's own locks prevent it. On Postgres, before it
checks that the store is empty, the restore locks every table, `derived`
included, `IN ACCESS EXCLUSIVE MODE` until the commit. On SQLite, its
`BEGIN IMMEDIATE` holds the single write lock until the commit. So:

- A server that starts its checks during the restore waits for the commit
  on Postgres, then sees the store not new (or marked, if the snapshot was).
  On SQLite its reads go on and see an empty store, but its marker write
  (step 4) waits for the commit, and step 5 indexes what the restore
  brought.
- A server that found the store empty before the restore began writes the
  marker during it. The write waits for the commit on both, and step 5
  indexes the restored squashes.
- A marker written before the restore took its lock is one of the rows the
  restore deletes.
- If a wait ends on a lock or statement timeout, the marking fails and the
  store stays unmarked, which is safe; the server warns and goes on.

Nothing in the restore writes `derived` outside its own transaction, and
the locks are the ones restores have always taken. A restore into a store
in use is refused, or replaced with `--force`, as before. Two servers
starting at once take no lock of their own and do not wait on each other.
`a_server_starting_during_a_restore` runs both orders on SQLite and on
Postgres. On Postgres it fails if `derived` is left out of the lock.

**Going back.** An older server on a marked store is the case `--undo` is
for, as before; a new store is no different.

**Left out.** The review index marker (ADR 0128) is not set on a new store
by this change. Without it lookups are slower, never wrong, and setting it
at start safely needs the write guard that `index-reviews` takes, which a
starting server does not hold. A new operator still runs `index-reviews`
once.

The contract check `check_new_store_contract` (leep-core) runs on memory,
SQLite and Postgres: a store is new until a changeset, a ref or a ref log
entry is stored, and the marker row does not change that.

## Related
A private review ref, readable by named identities only, has been suggested. A
squash of one could use the same row. But the row would then name changesets
others may not see, and a conflict report would show text from a merge base
they may not read. That design has to settle both; this one does not.

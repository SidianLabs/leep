# 0157. Lands needing no merge go first
Status: Accepted
Date: 2026-12-29

## Context
When many clients change the same line of one file, each batch of a ref
replays many lands that rewrite it. The first one whose base already has the
line's latest text lands; every other one is merged and conflicts. A client
that loses makes its change again on the head its answer names and lands
it again. But that redo waits behind the other clients' lands, which are
also stale and also merged one after the other. By the time it replays,
another client has usually won, and it loses again.

The wait for a fresh redo grows with the number of clients stuck on the
line. So the line lands more slowly, and more clients get stuck. A client
stuck on its change makes no other change, so changes elsewhere in the
tree fall off with it. Neither admission nor the clients' waiting rules
play a part: the queue stays far below its bound, and no land is refused.
The time goes in the serial replay of lands that cannot land.

## Decision
1. **A batch first takes the lands that need no merge.** That is any land
   whose only parent is a changeset of the ref's first-parent line that the
   leader's write map (ADR 0066) still holds, and none of whose paths the
   ref wrote since: the fast path's own test. Then come the other lands.
   Within each group, lands go in arrival order. Such a land is a redo made
   on the newest head, or a change elsewhere in the tree.
2. **The order is only a hint.** It decides which lands are looked at
   first, and nothing more. Each land still replays as before (ADR 0066,
   0072), and the replay decides whether it is clean, whatever the hint
   said. The cases the hint cannot see are left to the replay: a file that
   became a directory, a rename, a deletion, or a path below a changed one.
   The answers, refusals, land records and ref log are those of landing the
   batch's lands one after another in the order they replayed. A cold map
   after a restart, a lost lease or a move by another server judges no land
   clear, so the order is the arrival order until the leader's own batches
   have shown it the ref's writes.
3. **Some lands keep their place.** None of these moves ahead of the lands
   that need a merge:
   - a land that repeats a waiting land's changeset or land id, since the
     answers depend on which goes first;
   - a land that another waiting land names as its only parent, since lands
     put between them would turn the second one's fast-forward into a copy;
   - a land whose changeset has several parents, none, or more than 256
     changed paths.

   A stack whose base is not landed never counts as needing no merge, so a
   land never passes one it builds on. A rebase (ADR 0062) is never passed
   either. Only the first 1,024 waiting lands are looked at; those behind
   them keep arrival order.
4. **A land that needs a merge is passed over at most twice.** It is passed
   over when a batch leaves it out but takes a land that needs no merge and
   arrived after it. Once that has happened twice, the next batch takes it
   first, before the lands that need no merge, whatever arrives. A clean
   merge on other lines of the same file waits up to two batches more than
   before, and no longer.
5. **Admission is unchanged.** The queue's bound, the headroom kept for a
   person's land (ADR 0060) and the turns of refused lands (ADR 0156) count
   lands, whatever order they replay in.
6. **Nothing is persisted.** The order reads the write map that the fast path
   already keeps, and one `Hint` per waiting land (its parent and paths).

## Consequences
- Under contention, a fresh redo goes into the next batch instead of
  waiting behind every stale one, so the line lands about once a batch.
  Changes elsewhere no longer wait behind the merges of the contested line.
- A land that needs a merge may replay up to two batches later than in
  arrival order, also when its merge is clean.
- `leep_land_taken_ahead_total` counts the lands a batch took while one that
  arrived before them waited.
- The tests compare a batch's answers with landing its lands in the order it
  replayed them, and no longer assume arrival order.

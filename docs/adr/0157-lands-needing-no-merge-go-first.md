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
   on the newest head, or a change elsewhere in the tree. The order changes
   only while the ref has answered a land with conflicts in the last 2
   seconds. Without conflicts, the lands that need a merge merge cleanly, and
   putting them back only makes them later, so the batch takes arrival
   order, as before.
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
   - a land whose changeset has several parents, none, more than 32
     changed paths or 4 KiB of path names, or that costs more than 32 KiB
     to check. Checking a path against the write map looks the path up
     twice, among written files and directories, and each of its
     '/'-prefixes once, and hashes each key: its cost is twice its length
     plus the lengths of its prefixes, so a deep path costs its length
     times its depth. 32 paths of 100 bytes and 10 levels cost at most
     about 32,300.

   A stack whose base is not landed never counts as needing no merge, so a
   land never passes one it builds on. A rebase (ADR 0062) is never passed
   either. Only the first 1,024 waiting lands are looked at; those behind
   them keep arrival order. The leader checks lands against the write map
   in the order it would take them, and stops once it has found a batch's
   worth that need no merge, or when the next land would take the batch's
   checks past 2 MiB of cost; the lands it did not check count as needing a
   merge. That fits 1,024 lands of three ordinary paths each, and the limit
   per land keeps one land from using up the budget of the others. So the
   work under the queue's lock has a bound, whatever waits.
4. **No land is passed over more than twice.** A land is passed over when
   a batch leaves it out but takes a land that arrived after it, to replay
   now or in its next attempt: a land needing a merge, behind lands that
   need none, or a land needing none, behind lands whose change lost more
   often (item 6). A batch that closes early hands the lands it did not
   replay back to the front of the queue; each of them that arrived before
   a land the batch replayed, or keeps for its next attempt (a keyed land
   held for a failed land id lookup), was passed over too. Arrival is a number each land gets when it queues, so a land
   handed back keeps it. Once a land has been passed over `PASS_BOUND` (2)
   times, the next batch takes it first, before every land that arrived
   after it, whatever arrives. The lands taken that way go in arrival
   order, and if more are due than a batch takes, the rest wait at the
   front without being counted again. So the order only lets a land wait up
   to two batches more than arrival order would, and nothing waits without
   end. A queue that has seen no conflict for 2 seconds, and where none of
   the lands its batch would take in arrival order is due, takes them as
   before, without looking at the lands behind them.
5. **Admission is unchanged.** The queue's bound, the headroom kept for a
   person's land (ADR 0060) and the turns of refused lands (ADR 0156) count
   lands, whatever order they replay in.
6. **A change that lost goes before newcomers.** Each ref's queue remembers,
   in memory, how often each recent change was answered with conflicts.
   Among the lands that need no merge, those whose change lost more often go
   first; equal counts keep arrival order. A change is named by its author,
   its agent session if it has one, and the paths it changes. Its parent,
   message and contents are left out, because a redo changes them. The
   token is left out too, because one token is often a whole fleet. Two
   clients that share an author and change the same paths share a count,
   which only affects their order. A landed change is forgotten.
   The memory holds at most 4,096 changes per ref, dropping the oldest, and
   each for 5 minutes after its last loss, long enough for a redo merged by
   hand. An entry older than that counts for nothing. Old entries are
   dropped at the ref's next batch or loss, and the whole memory goes with
   the ref's queue once it has been idle 10 minutes. Idle queues are swept
   only when a later land asks for a queue, so a server that gets no more
   lands keeps the last memory until one comes.
   A restart forgets it, which only costs the order. Since all the losers
   of one batch are told the same head, that head cannot say who lost more
   often; the count can.
7. **Nothing is persisted.** The order reads the write map that the fast path
   already keeps, one `Hint` per waiting land (its parent, paths and change),
   and the memory of losses.

## Consequences
- Under contention, a fresh redo goes into the next batch instead of
  waiting behind every stale one, so the line lands about once a batch.
  Changes elsewhere no longer wait behind the merges of the contested line.
- The price: while conflicts come, any land may replay up to `PASS_BOUND`
  batches later than in arrival order. A land that needs a merge waits
  behind lands that need none, also when its merge is clean, and a land
  that does not touch the contested line can wait behind redos of it that
  lost more often. That bound is what limits the wait; nothing waits
  without end. On a ref without conflicts nothing changes.
- What it does not solve: the line still lands at most once a batch, and
  with pipelined batches (ADR 0072) about once in two, since a redo is made
  after its loss is answered, when the next batch has already been taken.
  The stale lands on the line are still replayed and answered with
  conflicts in their batches. And a redo that conflicts by its content,
  because another client wrote the same line differently, is not helped:
  going first only helps the one redo that wins.
- A redo that a client made seconds after its loss competes with newcomers'
  lands only. One made much later, on a head many lands old, needs a merge
  and is taken in arrival order like any other.
- `leep_land_taken_ahead_total` counts the lands a batch took while one that
  arrived before them waited.
- The tests compare a batch's answers with landing its lands in the order it
  replayed them, and no longer assume arrival order.

## Alternatives considered
- **Answering conflicts before a land queues.** A land arriving at a busy
  ref was checked against the stored head with the land check's dry run,
  and a conflict there answered at once, so the batch would not replay it.
  It answered almost nothing. Under contention the redos are made on the
  newest head, so the stored head shows them clean; they conflict with each
  other inside the queue, where the check cannot look. And its dry-run
  merges took CPU from the batch: on a ref with many clean merges, batches
  slowed down and fewer lands landed. It was dropped.

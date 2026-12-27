# 0152. Lands far behind their head
Status: Accepted
Date: 2026-12-27

## Context
When thousands of agents start from one head and land one small change each,
every land but the first is based behind its ref's head, the last ones by
thousands of changesets. A land asks two things of the history between its
base and the head: whether the head already holds it (`is_ancestor`), and
whether the head holds a copy of it (`landed_copy`). The first walked every
changeset landed since the base, the second up to 1,024 of them, for each
land anew. So a land cost more with every land since its base, and the first
of the two grew with the square of the herd's size.

## Decision
1. **Ancestry stops at the newest merge.** `last_merge-v1` names the newest
   merge on a changeset's first-parent chain. Above it a changeset's
   ancestors are that chain and nothing else, and the skiplist has already
   answered for the chain. So past 64 generations of distance `is_ancestor`
   answers "no" when there is no merge above the ancestor's generation, and
   otherwise walks from that merge. The row is a hint: absent or unreadable,
   the walk is the old one.
2. **The lands of a batch share one window on the head's line.**
   `land_window.rs` keeps the newest 1,024 changesets of the line with an
   index of the changesets they are copies of, and moves up with the head.
   It answers only where the full scan would give the same answer: one
   parent each, every `rebased-origin-v1` row read and sound, no copy of a
   copy. Anything else ends the window, and a land based below it is scanned
   for in full. So is one no lower than the head, since the scan looks at the
   head however low it is, and the window only at what is above the land. It
   lives in the attempt's `Origins` and is dropped with them.
3. **The fast path remembers 32,768 tips** (4,096 before), a few MB, so a
   herd's last lands still find their base in the write map.

## Consequences
- Where the history between a land's base and the head has no merge, those
  two questions cost the same however long it is. The fast path still needs
  the base among the newest 32,768 changesets; a land based further back is
  replayed in full.
- A land's answers, the ref log and what is durable before an answer are
  unchanged.
- History with a merge above a land's base still pays the walk from that
  merge down, and the full copy scan.

Tests: `land_window_tests` holds the window's answers against the full scan's
on random histories, stacks partly left out and heads lower than the question
among them, and lands a batch where the head itself is the copy;
`ancestry::tests` counts the changesets `is_ancestor` walks; `budget_tests`
bounds the reads of a land among copies. What a land may never do is covered
as before, by `land_*_tests`, `fault_tests` (a fault at every storage call of
a land) and `leep-e2e`'s `crash` (a killed server).

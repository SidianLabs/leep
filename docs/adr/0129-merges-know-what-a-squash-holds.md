# 0129. Merges know what a squash holds
Status: Proposed
Date: 2026-12-17

Would amend [0071](0071-criss-cross-merges-check-every-base.md).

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
S. Value: postcard `SquashOf { tip, behind }`, where `tip` is T and `behind`
lists T's ancestors that P lacks, newest first, at most 1,000.

**It is written at land.** `LandRequest` gains the optional `squash_of`, which
`leep land --squash` sets to T. Before the ref moves the server checks that S
and T have the same root tree and that S's only parent is an ancestor of T. A
claim that fails is a 400. When the server rebases S, the copy gets a row with
the same value, because S itself is then on no ref and can be collected.

**Merge bases use it.** For `merge_bases(a, b)`, each squash that only one side
holds adds its `tip` to that side, repeatedly, since T's history may hold
squashes too. The bases are the best common ancestors of the two sets. For the
stacked branch and the trunk that is T or T0.

The base is never the landed copy of S. Its tree also holds what others landed
in between, and against it the stacked branch would seem to delete their work.

**If T was collected,** the newest ids in `behind` that the other side holds
are added instead. They are in that side's history, so they exist. If it holds
none, the merge is made as today.

**Nothing else changes.** `is_ancestor`, `merge_base` (which `--squash` uses to
find P), land, the log, blame and gc keep the history as it is. The server's
merge, the review rules that judge a merge and the path-scope check
([0126](0126-path-scopes-hold-for-a-root.md)) all call `merge_bases`, so they
agree on what a clean merge is.

## Alternatives
- **A key in `extra` on S.** It would travel through the git mirror and an
  export. But it is a claim by a client inside hashed content: every reader
  would have to check it, and squashes that landed before could never get one.
  A row is checked once, by the server. `created-by-v1` and
  `rebased-origin-v1` already work this way.
- **T as a second parent of S.** Git's answer. The trunk would no longer be a
  line of single changes, which is the reason to squash.
- **A client command, `leep restack`.** The server would still judge the result
  against P, so a correct merge would look edited by hand.
- **Merging the landed review ref first, then the trunk.** It works today in
  some cases and helped once. It needs the ref to exist, and the second merge
  still has P as its base.

## Consequences
- New squashes only. An operator command could add rows for older ones by
  comparing trees, as long as their review tips still exist.
- Deleting a landed review ref lets T be collected. `behind` keeps stacked
  branches working after that. The row keeps no changeset alive.
- The row does not travel through the git mirror or an export. A store rebuilt
  from git merges as today. Backup and restore carry it; verify checks its
  shape; it goes with its changeset in a sweep; an operator may not drop it.
- If S was reverted on the trunk, a stacked branch that merges the trunk takes
  the revert without a conflict, as in git after a real merge. The merge
  report should name it.
- Where the stacked branch merged the trunk before S landed, there can still be
  two bases. ADR 0071's rules apply then, and a file that both branches edited
  can still conflict.
- The merge walks the changesets that only one side holds, up to 10,000, and
  reads their rows. Past that it is made as today. S can have a lower
  generation than T, so T has to be an extra start of the walk: an edge from S
  to T would break the walk's order.
- A plain land that the server rebases has the same problem for a branch
  stacked on the original. `rebased-origin-v1` links the two, but such a copy
  does not have its original's tree. This ADR leaves it out.
- Compatibility: an old client sends no `squash_of` and an old server ignores
  it. Both merge as today.

## Before this is accepted
- Replay the cases of 2026-12-17 on a local server, with and without the rule.
- Test a squash the server rebased and check that the others' work survives;
  also a false claim, a reverted squash, a collected T, a branch on an earlier
  tip, and three stacked branches landed in order.
- Measure merges on a trunk of 10,000 squashes.

## Related
A private review ref, readable by named identities only, has been suggested. A
squash of one could use the same row. But the row would then name changesets
others may not see, and a conflict report would show text from a merge base
they may not read. That design has to settle both; this one does not.

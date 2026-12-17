# 0126. A path scope holds for a root and everything it spawns
Status: Accepted
Date: 2026-12-17

Amends [0112](0112-delegated-agent-identities.md), "Scopes".

## Context
ADR 0112 checks a path scope over the changesets that the caller or one of
its descendants created, and takes every other creator's work as already on
the server. An operator who gives a root `"paths": ["src"]` means the root
and all its agents, but a child is not its parent's descendant, nor its
sibling's, so the work of one was outside the check of another.

## Decision
**For a caller with a path scope, the work of every identity under the same
root counts as the caller's own.** A scope must hold for a root and
everything it spawns. The root is the first segment of a principal's name
(ADR 0112), so this reads nothing new.

**Until a ref holds it.** A changeset of another identity of the root (an
ancestor, a sibling) that some ref's history holds has landed, and was
checked against the scope of whoever landed it. It is history, like
another root's work. Without this a child narrower than its root could not
build on a trunk the root lands on. The caller's own work and its
descendants' count whether or not a ref holds them, as before.

Work of other roots, and callers without a path scope, are as before: as
ADR 0112 has it, a scoped caller may land what a separately issued root token
created.

The project's coordinating agent took this decision in the owner's absence.

## Amendment (2026-12-17): what is checked, and from where
**Everything the target ref would gain is looked at.** The walk goes from the
new head through every changeset, whoever made it, down to what the target
ref already holds. Only those of the caller's root are held to the scope, but
another's changeset no longer ends the walk, nor does one that only some
other ref holds: landing on one ref says nothing about another. This replaces
"until a ref holds it" above, for the caller's own work too.

**What the default ref holds ends it too, unless a land policy applies to the
target.** A review branch is brought up to date by merging or rebasing onto
the trunk, which takes in what wider identities landed there; refusing that
would stop every narrower child each time its root lands. A ref with a land
policy has rules of its own, so only its own history counts there, also when
it does not exist yet.

**What a scope promises.** On a ref with a land policy: nothing made under
the root reaches it from outside the scope, unless an identity that may lands
it there. On any other ref: the same for work that neither it nor the default
ref holds. It does not promise that such a ref keeps its content; a ref that
must needs a land policy.

**A copy counts as its original's creator's, and what it is based on is
looked at like the rest.** If nobody was recorded for the original, the copy
counts as the caller's.

**A merge must be a clean merge outside the scope.** At every path outside
the caller's scope, a merge made under its root must hold what Leep's own
merge of the same two parents, in the same order, would, and the parents must
not conflict there. What the merge holds counts, not what it records.
A merge of more than two parents, which Leep never makes, must equal every
parent outside the scope.

**At most 256 merges are compared per request.** A branch that merges the
trunk every working day for a year has about 250. Past that the land is
refused and says to land in smaller steps. A server remembers the merges it
found clean (10,000 of them, in memory), so sending the land again also goes
further.

## Consequences
- An agent whose scope is narrower than a sibling's cannot land that
  sibling's unlanded work outside its own scope, or anything stacked on it.
  The sibling, or an ancestor whose scope covers it, lands it first.
- Refused since the amendment, outside the scope:
  - work that only a third ref holds;
  - on a ref with a land policy that is behind the trunk, a branch that took
    the trunk in;
  - a merge that puts a path its first parent changed back to what the second
    parent, and the merge base, have;
  - a merge that keeps its first parent's version of a path the parents
    conflict on: either side is a choice.

  An identity whose scope covers the paths lands those first.
- Each changeset walked costs an ancestry lookup on the target ref, at most
  one more on the default ref, its creator record, and, when it has none,
  the reads that follow its rebase links. The walk covers what the target
  lacks, others' work included, and gives up after 10,000.
- Each merge compared costs about what making it did: a diff of the second
  parent against each merge base, reads of the first parent at the paths that
  differ, and a text merge of each file outside the scope that both sides
  changed. In a criss-cross the bases are merged with each other as well.
  No merged text is stored. Every changeset's root tree is recorded when it
  is created; if such a record is missing, the check derives and stores it,
  as any read of that tree does.
- The check is made once per request, against the target as it then is. If the
  target or the default ref is moved backwards before the land completes, the
  land can carry what the check took as already held.
- No stored format, token or `/v1` shape changes.

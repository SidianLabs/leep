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

## Consequences
- An agent whose scope is narrower than a sibling's cannot land that
  sibling's unlanded work outside its own scope, or anything stacked on it.
  The sibling, or an ancestor whose scope covers it, lands it first.
- Each such changeset costs one ancestry lookup per ref until a ref that
  holds it is found. A walk stops at the first one that has landed, so this
  is paid for unlanded stacks only.
- No stored format, token or `/v1` shape changes.

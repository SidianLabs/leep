# 0003. Changesets store deltas; everything else is derived
Status: Accepted
Date: 2026-10-15

## Context
Git commits point at full trees, which couples write cost to repository shape
and makes every index part of the core format.

## Decision
A changeset stores only its changed paths relative to its first parent (like
Mononoke's bonsai changesets). Trees, generation numbers, ancestry, blame and
history are derived data, computed by pure functions of the changeset and its
parents' values, and stored under `(kind, key)`.

## Consequences
New indexes ship without format or client changes. Derivation must be
iterative and idempotent. The first read of an un-derived changeset pays the
derivation cost.

## Amendment 2026-12-25: ancestry rows that do not decode
A derived row is a pure function of its changeset and the parents' rows,
so a reader need not trust a damaged one. A `skiplist` row that does not
decode (short, generations not descending, or naming its own changeset)
or a `generation` row that does not decode used to fail every read of it.
On the head of a ref, or on a changeset its first-parent chain passes,
that was every non-fast-forward land onto the ref, and for a generation
row every changeset created on it. Such a row is now computed from the
parents for that read, as derivation would, and kept in the process's
cache; the row is not written. A changeset derived on such a parent
stores its true rows. A run of damaged rows is computed with an explicit
stack, nearest the root first, never by recursion. Each is warned about
and counted once per process (`leep_derived_damaged_rows_total`, by
`kind`). `verify --full` still reports the row, since it compares the
stored row itself, and `leep-server repair rederive --kind KIND` rewrites
it (ADR 0025). A row that decodes to a wrong value is not detected here;
verify reports it. A failed store read is still an error, and so is a
changeset that is not stored.

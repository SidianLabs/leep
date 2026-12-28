# 0122. Text merges have a cost limit
Status: Accepted. Amended 2026-12-28 (below): a cheap merge costs little to
price.
Date: 2026-12-17

Amends [0019](0019-merge-rebase-revert.md) and
[0020](0020-request-limits.md). Closes finding S-10 of
[SECURITY-REVIEW.md](../SECURITY-REVIEW.md).

## Context
The server merges a file both sides changed with `diffy`, whose Myers line
diff takes time quadratic in the differing lines. Two unrelated 40,000-line
versions took 16 to 25 s. The merge ran on an async worker, where the
request timeout cannot stop it, in `merge`, `rebase`, `land` and
`rebase-onto`, so one write token could hold CPUs for as long as it liked.

A deadline would bound it, but then whether a merge succeeds would depend on
how busy the server is. Two servers, or one server twice, must answer the
same.

## Decision
Every text merge is priced before it is made (`text_merge::MergeWork`). The
price is counted in steps from the three texts alone:

- one step per 8 bytes of text, for splitting and hashing it;
- the steps of the first and dearest search of each of the merge's two
  diffs: one per diagonal visited, eight to start a run of equal lines and
  one per 16 lines of it;
- the differing lines times the length of the part that differs, over 128,
  for the searches that follow.

A step takes 5 to 12 ns. A merge is refused when it costs more than 2^28
steps (at most about 5 s of one core, pricing included), or more than is left of the 2^29 its operation may spend: one `merge`
request with all its merge bases, one `rebase`, or one attempt of a land
with its whole stack. Pricing stops at the limit, and at once when the lines
only one side has already put the merge above it.

A refused merge is an error (400), naming the file and what to do. It is not
reported as a conflict: the server has not looked whether the sides
disagree. Nothing is stored and no ref moves. Other lands of the batch go on.
`leep_text_merges_refused_total` counts refusals.

`diffy` still makes every merge, so a merge that is not refused gives what it
always gave. Merges of more than 2,000 lines or 64 KiB run on blocking
threads, at most half the cores at once, shared with the review carry
check (ADR 0089).

## Consequences
- Two sides that each replace 11,000 lines with 11,000 others still merge,
  as do 1,000 edits a side in a file of 100,000 lines. Beyond that, whoever
  merges makes one side's change again on top of the other's file.
- A merge that is made costs up to twice what it did, for the pricing. For
  files of ordinary size that is well under a millisecond.
- The limits are part of what a merge answers, so they are constants, not
  flags: servers of one deployment must agree.
- To the git mirror (`--on-divergence merge`) a refusal is a divergence it
  cannot merge: it asks once for each pair of heads and reports `diverged`
  with the reason until a side moves. (At first it was a failed request,
  retried with backoff: the costly merge again, for the same answer.)

## Amendment of 2026-12-28: a cheap merge costs little to price
A land's merges run one after another, ahead of every land queued behind it,
so on a busy ref their pricing and the way to a blocking thread add up. Three
changes, none of which alters a price, a limit or what a merge gives, except
that the last lets a land through to its conflicts that was refused before:

- The lines both texts start with and end with are found by comparing bytes,
  and only those between are numbered and searched. The search skipped them
  already, so the price is the same number.
- Texts of up to 10,000 lines and 128 KiB together, no line longer than 1,000
  bytes, whose merge costs at most 2^16 steps are merged on the async worker
  too. The price leaves out what one large conflict costs, so the lines bound
  the wait: up to 6 ms in 7,300 such merges of made-up texts, pricing
  included. Texts of up to 2,000 lines and 64 KiB together are merged there
  whatever they cost: about 10 ms when they share few lines.
- A conflicting land of one changeset answers with the merge it made on the
  head. It made the same merge again to answer for the whole stack, and paid
  for it twice out of its 2^29 steps: such a land that cost more than half of
  them was refused, and now gets its conflicts.

Measured with 256 agents, a tenth of whose changes rewrote the first line of
one file of 2,570 lines (PostgreSQL, the server on 2 cores, runs of 60 s, two
before this ADR and three of each of the others):

| Server | Replay of a land that conflicts | Lands a second |
|---|---|---|
| before this ADR (3e95e253) | 1.5 ms | 20 to 24 |
| with it (4253cbf8) | 2.8 to 2.9 ms | 14 to 17 |
| with the three changes | 1.0 to 1.4 ms | 19 to 29 |

## Alternatives
- **A line limit**, as the carry check has: refuses large files with small
  changes, which are cheap and common (lockfiles, generated code).
- **A cheaper diff with a cutoff** (git's heuristics): changes results of
  merges that succeed today.
- **Reporting a conflict**: clients would write conflict files for a
  disagreement nobody found.

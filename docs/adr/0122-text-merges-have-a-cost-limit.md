# 0122. Text merges have a cost limit
Status: Accepted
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

## Alternatives
- **A line limit**, as the carry check has: refuses large files with small
  changes, which are cheap and common (lockfiles, generated code).
- **A cheaper diff with a cutoff** (git's heuristics): changes results of
  merges that succeed today.
- **Reporting a conflict**: clients would write conflict files for a
  disagreement nobody found.

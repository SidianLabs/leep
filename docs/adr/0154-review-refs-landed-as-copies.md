# 0154. Review refs landed as copies
Status: Accepted
Date: 2026-12-27

## Context
`leep who PATH` (`GET /v1/review-refs`) and the `review_ref` land notices
(ADR 0140) leave out a review ref that the default ref holds: its tip is an
ancestor of the default ref's head, or a squash holds it (ADR 0129). Work
often reaches the default ref another way, and the ref then stays named:

- (a) **A land the server rebased.** The default ref holds a copy of the
  tip, with a `rebased-origin-v1` row that only the server's rebase writes
  (a clean cherry-pick writes one too). The ref dropped out only while
  every file it changes was the same on the default ref, and was named
  again as soon as the default ref changed one of them.
- (b) **A conflict resolved and landed.** `leep_resolve_and_land`, or a
  conflicted cherry-pick finished with `leep commit`, lands a new
  changeset whose `leep.rebased_from` names the tip. That is the client's
  claim: no row proves it, and the files differ from the ref's.
- (c) **The change redone by hand.** Nothing links it to the ref.

## Decision
- **The default ref's recent line is read once per head.** Up to 1,024
  changesets from its head, by hops, the bound of a land's own copy scan.
  For each, its `leep.rebased_from` and, when it names one, its
  `rebased-origin-v1` row, following the originals up to 8 links. A new
  head above the last one reads only its new changesets; any other head
  reads the line again. The answer is kept in memory, one head at a time,
  and is shared by every ref and every land until the head moves.
- **A server copy of the tip holds the ref.** When the line reaches the
  tip by rows alone, the ref counts as held in both views, as for an
  ancestor: it is not named, also after the default ref changes its files
  again. A row is written only by the server's rebase, and a land's
  rebase copies the whole stack under the tip, so the copy proves the work
  is there.
- **A claim names the copy, and keeps the ref out of the notices.** When
  some link is only a claim, `GET /v1/review-refs` still names the ref and
  adds `reworked`, the changeset on the line (a `/v1` addition, absent
  otherwise), and `leep who` prints `main has a reworked copy, SHORT` under
  it. The land notices leave it out. A claim is enough for that: a notice
  is advice that blocks nothing, what the ref shares is already on the
  default ref, and `who` still shows the ref with its copy, so a false
  claim hides nothing from someone who looks.
- **(c) stays as it is.** Without a link, the files decide, as before: the
  ref is named while one file it changes differs on the default ref. The
  ways out are to land a merge of the tip that keeps the default ref's
  tree, or to delete the ref.
- **Nothing persisted changes.** The rows and claims read already exist.

## Consequences
- A copy past the line's 1,024 changesets, or past 8 links, is not seen;
  the ref is then named as before.
- The first look after a restart or a move that is not forward reads up to
  1,024 changesets and their rows; later heads read only what is new.
  `leep_review_main_line_read_total` counts the changesets read.
- A reworked ref leaves the notices at once; it leaves `who` only when it
  is deleted, when it stays quiet for 14 days, or when it is landed.

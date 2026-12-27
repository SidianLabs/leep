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
  `rebased-origin-v1` row, following the originals up to 8 links. A
  `leep.rebased_from` that names more than 8 ids claims nothing, since any
  writer chooses that text, and one line notes at most 8,192 originals;
  past that nothing more is claimed. A new head above a kept one reads
  only its new changesets, so a line extended head by head knows up to
  about 4,096; any other head reads the line again. The lines of the last
  4 heads are kept in memory: around a land on the default ref, requests
  that still carry the old head come in beside those with the new one,
  and each answers from its own head's line. A head is never answered
  from a newer head's line, which after the default ref moved back would
  hold copies the head does not.
- **A ref is held when all of it is on the line by the server's copies.**
  A row is written only by the server's rebase. A land rebases the whole
  stack under the tip, but a clean cherry-pick copies one changeset and
  writes a row for it too. So the ref's changesets that are not ancestors
  of the default ref are walked down from the tip, iteratively, at most
  256 of them. When each has a copy on the line by rows, the ref counts as
  held in both views, as for an ancestor: it is not named, also after the
  default ref changes its files again. A copy the default ref later
  reverted still counts, as an ancestor that was reverted does.
- **Otherwise a copy of the tip names the ref with it.** When the tip is
  on the line but some changeset below it is not, or is there only by a
  claim, or is a merge, or the walk reached its bound, `GET
  /v1/review-refs` still names the ref and adds `reworked`, the changeset
  on the line that copies the tip (a `/v1` addition, absent otherwise),
  and `leep who` prints `main has a reworked copy, SHORT` under it. That
  covers a conflict resolved and landed, and a stack whose top alone was
  picked.
- **The notices leave a ref out only when all of it is on the line.** By
  ancestry, a row or a claim, for every changeset below the tip as for the
  tip; what it overlaps is then on the default ref already. A ref with
  only its top picked stays in them, since what its lower changesets
  change is not there. A claim is enough here: a notice is advice that
  blocks nothing. Claims are forgeable, so a false claim can keep a
  notice away; `who` still names the ref with its copy, so it hides
  nothing from someone who looks.
- **`reworked` is shown to who may read there.** The copy is a changeset
  on the default ref. Today every reader may read every changeset and ref
  (ADR 0112 limits writes only), so a caller who may see the review ref
  learns no id they could not see before. The field still passes the same
  read check, at the copy, for every file named with the ref, so it is
  left out for a caller refused one once reads are narrowed.
- **A line that cannot be read leaves the ref open.** The ref is named
  without `reworked`, and the failure is logged once per head.
- **(c) stays as it is.** Without a link, the files decide, as before: the
  ref is named while one file it changes differs on the default ref. The
  ways out are to land a merge of the tip that keeps the default ref's
  tree, or to delete the ref.
- **Nothing persisted changes.** The rows and claims read already exist.

## Consequences
- A copy past the line's reach, past 8 links, or past the limits on
  claims is not seen; the ref is then named, and kept in the notices, as
  before.
- The first look after a restart, or at a head with no kept line below
  it, reads up to 1,024 changesets and their rows; later heads read only
  what is new. `leep_review_main_line_read_total` counts the changesets
  read.
- Judging a ref reads its changesets below the tip down to the default
  ref's ancestors, up to 256, once per ref and head; a longer stack is not
  held this way and stays named.
- A reworked ref with all of it on the line leaves the notices at once;
  it leaves `who` only when it is deleted, when it stays quiet for 14
  days, or when it is landed.

# 0110. Review requests leave the inbox: superseded, expired, answered
Status: Accepted
Date: 2026-12-12

Amends [0086](0086-review-requests-and-creators.md) (request states) and
[0087](0087-review-requests-close-by-content.md) (what closes a request).

## Context
A review request closed only when its change landed on its target ref or
its requester withdrew it. Agents ask for review of work on a review ref
and then move on: they land more commits and ask again, or never land on
the target at all. Their old requests stayed open in every inbox they
named (one from three waves back was still in a reviewer's inbox), counted
toward the requester's 100 open requests, and nothing could close them.
Agents also polled `GET /v1/review-requests` to wait for work.

## Decision

### 1. Two new ways to close, stored as withdrawals
- **Superseded.** When a principal opens a request for ref R, its open
  requests for R whose changeset is on the first-parent chain of the new
  changeset, and that were opened before the new changeset was created
  (its `created-by-v1` time, through server rebases), are closed. The
  creation-time test keeps a stack asked about entry by entry open: its
  changesets all existed before the first request. A changeset with no
  creator row supersedes nothing. The new request must also ask every
  reviewer the old one asked (or be open to anyone): a request to cy about
  newer work does not take rhea's request away while the work still needs
  rhea.
- **Expired.** An open request older than the server's
  `--review-request-expiry` (default 3 days, `off` to keep them) is closed
  when a listing or a read sees it, as a listing already closes requests
  whose change a raw ref move put on the ref.

Both are stored as `state = 'withdrawn'` with `landed_as` set, a column a
requester's withdrawal never sets: the superseding changeset, or the
request's own changeset for an expiry. No column or state text is added,
so older servers and clients read them as withdrawals, and a downgrade
needs nothing. `ReviewRequestEntry` gains `closed_reason` (`landed`,
`withdrawn`, `superseded`, `expired`; unknown values decode as `unknown`)
and `superseded_by`; on the wire `landed_as` is left out for these rows.

### 2. Answered requests leave the inbox on the server
`GET /v1/review-requests?reviewer=X&unanswered=true` leaves out requests X
approved or rejected and requests open to anyone that someone answered.
The request stays open (a verdict is not a close: verdicts change, and an approved
request still has to land) and stays in `--mine` and `--all`.

### 3. Waiting listings
`wait=SECS` holds a listing that would list nothing until something is
listed or the wait (capped by the events long-poll bound, 30 s) is over.
It wakes when this process opens or closes a request and rechecks every
5 s for requests opened through other servers, expiries and withdrawn
verdicts. It is admitted by the events waiter class (ADR 0099), not the
token's concurrency permit. `leep review inbox --wait` asks with `wait`
and `unanswered`, and falls back to its backoff against servers that
answer at once.

## Consequences
- `state=withdrawn` filters also list superseded and expired requests;
  clients tell them apart by `closed_reason`.
- Expiry is lazy: a request nobody lists stays open in the table until
  someone does. Nothing needs a background job. Listings and reads may
  therefore write (for read tokens too), so they cannot be served from a
  read replica.
- Expiry compares the reading server's clock with the `created` time the
  opening server wrote; with several servers it moves by their skew.
- A waiting listing answers at once when `unanswered` emptied a page that
  has a `next`, so the client reads on instead of waiting.
- A supersede that races the insert of the new request can leave the old
  one closed if the insert then fails; the requester asks again.

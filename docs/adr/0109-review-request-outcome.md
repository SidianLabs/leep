# 0109. A review request shows its outcome; a verdict does not close it
Status: Accepted
Date: 2026-12-12

Amends [0086](0086-review-requests-and-creators.md) and
[0087](0087-review-requests-close-on-reviewed-land.md).

## Context
A wave of twelve agents made 13 review requests on one server; 9 were
approved and 2 rejected. Every one still read `open` in
`GET /v1/review-requests`, `leep review inbox` and `leep review show`, so
nobody could tell which were done without reading `approved_by` and
`rejected_by` and working out whether every asked reviewer had answered.
A rejected request's reason was only in `leep review list <changeset>`,
which the requester had to know to run.

## Decision
`ReviewRequestEntry` gains two derived, optional fields, computed on every
listing from the same batch read as `approved_by` and `rejected_by`
(ADR 0087) and never stored:

- `outcome`: `pending`, `approved` or `rejected`
  (`ReviewOutcome::of`). Any current reject makes it `rejected`: a reject
  blocks the land until it is answered or withdrawn. Otherwise it is
  `approved` when every named reviewer approves, or, for a request open to
  any reviewer, when someone does; else `pending`. Reviewers who were not
  asked count only through a reject. An unknown value from a newer server
  decodes as `unknown`; a client talking to an older server derives the
  outcome itself from `reviewers`, `approved_by` and `rejected_by`.
- `verdicts`: `[{reviewer, verdict, comment?, timestamp}]`, the verdicts
  behind those lists with their comments, so a reject's reason is where
  the request is. Withdrawn verdicts are not listed.

**A verdict does not close the request.** `state` keeps meaning the
request's life (`open` until it lands or is withdrawn), and the outcome is
shown beside it:

- Verdicts change and are withdrawn (ADR 0063). A derived outcome follows
  them with no write; a stored `approved` state would have to be reopened,
  and ADR 0086 closes a request exactly once with a conditional update.
- An approved request still has work to do: it has to land. Closing it
  would drop it from `open=true` and `leep review inbox --mine`, which is
  where the requester tracks what to land next. A land still closes it as
  `landed` (ADR 0087), so approved-and-landed reads as landed.
- A rejected request is answered by a new changeset, and so a new request;
  the requester cancels the old one (`leep review cancel`), which says
  that the rejection was dealt with rather than the server guessing.
- A reviewer's inbox already leaves out what that reviewer answered, so
  open approved requests do not clutter it.

The CLI leads an open request's line with its outcome (`#11 approved …`,
`#12 rejected …`, `#13 open …` while pending) and prints each reject's
reason under it (`rejected by bo: <comment>`); `--json` keeps
`"state": "open"` with `"outcome"` beside it. The MCP inbox says
`[open, approved]`.

## Consequences
- No persisted format changes; two optional wire fields, omitted when
  empty or unknown, so older clients ignore them.
- A listing carries reject and approval comments (each at most the review
  comment limit) for the reviewers that answered: larger pages, no extra
  reads.
- Carried verdicts (ADR 0085) are not in `outcome`, as they are not in
  `approved_by`; `review status` stays the judge of whether a land may
  proceed. An `approved` outcome is not a land permit: path owners
  (`OWNERS`) and policy may still want more.

## Alternatives considered
- **New stored states `approved` / `rejected`.** Needs a migration, breaks
  "closed once, never reopened", and hides approved work that has not
  landed from the open lists.
- **Close on approve, keep open on reject.** Same problems for approvals,
  and an asymmetric rule readers would have to learn.
- **Filter `outcome=` on the server.** Outcome is derived after the page is
  read, so a filter would break paging; clients filter the page instead.

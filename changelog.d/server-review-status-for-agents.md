### Review status tells an agent what to wait for
- **Added.** `GET /v1/changesets/{id}/review-status` says
  `review_required`: whether a land of this one changeset on the ref is
  judged by its reviews, from the same policy the land uses. A land judges
  every changeset it adds, so a stack is asked about changeset by changeset.
  `leep review status`, `review show` and a stack's list add one line,
  `REF requires no review: a land there does not wait for one`, beside the
  verdict, which stays the reviewers' answer: the exit status and `--wait`
  are as on any ref, and `--wait` says once on stderr that a land would
  not wait. The MCP's `next_step` says both facts, and on such a ref still
  names a rejection or an unreadable review and what to do about it, with
  that landing over it is the requester's decision, not the agent's.
- **Added.** Each path's `unreadable_by` names the reviews the server
  cannot read. A land counts them as rejections until the reviewer gives a
  verdict again, and the status now says so instead of showing a plain
  rejection. Request verdicts carry `unreadable: true` for them.
- **Added.** For a write token, each pending or rejected path that has
  owners says `approvable`: whether at least one owner may approve it now.
  A missing field means not known. `leep review status --wait` stops when
  nobody can approve a path.
- **Added.** `GET /v1/review-requests` takes `requester=me` and
  `reviewer=me` as the caller (`review-requests-me`). `leep review inbox`
  and `leep_review_inbox` use it and skip `whoami` where the server has it.

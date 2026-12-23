# 0135. Sync and rebase leave out commits the target already holds
Status: Accepted
Date: 2026-12-23

## Context
A land can succeed while the working copy stays on the commit it sent: the
server rebased it onto a moved head, and moving the files to the copy
failed (the server went away right after answering, say). `leep land` then
exits 0 and says so (since 77508bfe), and the base is still the original.
The next `leep sync` or `leep rebase` replayed every commit between the
merge base and the base onto the head with `POST /v1/rebase`, the landed
one included. Its copy changed nothing, became the new base, and the next
land sent it: the change's message appeared twice in the target's history.
The soak found it around a server restart (`history_duplicate`, one run in
ten with seed 1 on Postgres).

`leep land` already avoids this for a stale base: the server looks for a
copy of each stack member in the head's history before replaying it
(`landed_copy`, counting only copies its own rebase made). `sync` and
`rebase` had no such lookup.

## Decision
- `POST /v1/landed-copies {onto, changesets}` answers, for each changeset
  in order, the copy of it that `onto`'s history holds, found exactly as a
  land finds one (the same bounded scan, rows the server's rebase wrote
  only, never a `leep.rebased_from` claim), or `null`. At most 1,024
  changesets, the land stack's cap. It reads only; it is classed as a write
  request like `/v1/rebase`, which its callers send next. Servers list
  `landed-copies` in `/v1/ready`'s features.
- Before replaying, `sync` and `rebase` ask it about the whole stack, and
  leave out every commit it names. A server without the feature is not
  asked, and every commit replays as before.
- A commit whose replay comes out with no changes while it had some is
  also left out: the target already had its change. A commit that was
  empty on purpose is kept.
- Each one left out is printed (`Skipped ID: it is already on REF as
  COPY`, or `REF already has its change`) and listed in `--json` as
  `skipped: [{commit, landed_as?, why}]`, `why` being `landed` or
  `empty`. When every commit is left out, the working copy ends on the
  head with nothing local left to land. Uncommitted edits are carried over
  as before.

## Consequences
- The lookup is per commit of the original, not of what it changes: a
  commit of the user's that `main` reverted after it landed is left out
  (its copy is there), while a cherry-pick of it, made on a base that
  lacked it, replays and brings the change back, since no copy of the pick
  is on the target.
- One `/v1/ready` and one `/v1/landed-copies` request more per `sync` or
  `rebase` that has local commits to move; none otherwise.
- The landed copies of a long-forgotten commit may be past the scan
  window; it then replays as before, and the land's own checks decide.

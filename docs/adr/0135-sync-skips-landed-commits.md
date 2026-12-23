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
- Each one left out is printed (`Skipped ID: it landed on REF as COPY`,
  or `replayed onto REF it changes nothing`) and listed in `--json` as
  `skipped: [{commit, landed_as?, reverted_by?, why}]`, `why` being
  `landed` or `empty`. When every commit is left out, the working copy
  ends on the head with nothing local left to land. Uncommitted edits are
  carried over as before.
- A commit whose copy landed is left out even if the target reverted that
  copy since: replaying it would undo the revert, and a land of it would
  not replay it either. Its change is then not on the target, so the words
  never say it is; the line names a changeset among the target's last 200
  whose `leep.revert_of` names the copy, and `leep revert` of it, which
  brings the change back. A revert that a later changeset there reverts
  in turn no longer keeps the change out, and is not named.
- `leep land` names, in the same words, each member of its stack the
  server left out because the ref's history has its original (or, for an
  empty server copy, the original's landed copy), lists them in `--json`
  as `skipped: [{commit, original?, landed_as?, reverted_by?}]`, and says
  `Nothing new landed` when it left out every one. A refused
  `leep cherry-pick` of a changeset the base has gives the same hint.
- The features request, and the lookup, must answer: a failure or an
  answer of the wrong length stops the sync before anything changes, so
  the duplicate cannot come back unseen. Only a server that answers and
  does not list the feature takes the old path. Stacks longer than 1,024
  are asked about in chunks.

## Consequences
- The lookup is per commit of the original, not of what it changes: a
  commit of the user's that `main` reverted after it landed is left out
  (its copy is there), while a cherry-pick of it, made on a base that
  lacked it, replays and brings the change back, since no copy of the pick
  is on the target.
- A copy whose generation is below its original's (another agent's
  cherry-pick of a commit deep in a local stack) is past the scan's bound;
  its original is then left out as `empty`, not `landed`.
- One `/v1/ready` and one `/v1/landed-copies` request more per `sync` or
  `rebase` that has local commits to move; none otherwise.
- The landed copies of a long-forgotten commit may be past the scan
  window; it then replays as before, and the land's own checks decide.

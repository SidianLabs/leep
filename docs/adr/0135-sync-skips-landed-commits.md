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
  whose `leep.revert_of` names the change, and `leep revert` of it, which
  brings the change back. A revert that a later changeset there reverts
  in turn no longer keeps the change out, and is not named.
- A revert names the id the reverted changeset had where it was made, and
  a rebase keeps that, so a change and its revert landed together as
  copies leave a revert that names the local id. The look therefore knows
  each changeset by its id and by what `leep.rebased_from` says it was
  copied from, at the start (the copy, what it and the commit were copied
  from) and at each link of the chain. A revert of the copy and one of
  the original are two reverts: neither alone brings the change back, so
  none is named. When an id may be missing, the words say what was looked
  for and never that there is no revert. `leep.rebased_from` is a claim a
  client writes; here it only chooses words, and nothing is decided by
  it.
- `leep land` names exactly the members of its stack the land answer's
  `skipped` lists ("Amendment: the land answer says what it left out"),
  with the server's reason and evidence, in the same words, and looks up
  only the revert of that evidence; it says `Nothing new landed` only when
  the answer's `moved` is false. Without the list it names none, and an
  older server's answer prints as before. `--json` passes `moved` and
  `skipped` on as they came, with a found revert in
  `skipped_reverted_by`. A refused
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
- Amended: a land's conflict answer (`clean` and `conflicts`, the strict
  pre-check, the "one changeset at a time" answer) leaves out the changes
  of the members the replay skips, as the replay does; before, its single
  merge of the stack's top brought back a change the head had reverted.
  A path a landing member edited on top of a skipped member's change
  cannot be split from it and is answered as a conflict between the
  head's file and the stack's, every difference marked, never as clean;
  a path that was clean before can now be a conflict. The skip decisions
  are made once for the whole stack, before anything replays, and both
  the replay and the answer use them.
- Amended: the land's check that a member's own parent holds the change
  reads what squashes hold (ADR 0129). A squash has its tip's tree on a
  parent of the trunk and its own message, so the changesets it squashed
  are not in its history and none of them looks like it; a branch that
  took a change in through a squash, reverted it and picked it again had
  that pick skipped by the land, which lost the change without a conflict.
  Once the walk finds nothing, it reads the `squash-of-v1` rows of what it
  walked and of what they name, and treats those changesets as in the
  parent's history. A damaged row, or a named changeset no longer stored,
  replays the member, as an unreadable history does. A squash stored
  without a row (by a server older than ADR 0129, or after a refused
  claim) cannot be told from any other changeset and is still not seen:
  such a pick is still skipped. Treating every changeset as a possible
  squash would replay every copy of a change the head has, bringing back
  changes the head reverted, which the skip exists to prevent.

## Amendment: the land answer says what it left out

A client cannot tell from `landed` alone which members of its stack a
land left out, and a guess from lookups afterwards is false in places:
`leep land` follows a stack back at most 64 changesets from its tip
(`MAX_STACK` in `leep-cli`'s land command) and stops at the merge base's
generation, and a retry whose copies were all there looks like a land of
nothing. The server knows exactly, so the landed answer
says it: `moved` (the land moved the ref) and `skipped` (each member left
out, with its reason and the changeset in the history behind it), both
additive and absent when not known (FORMATS.md, "Land answer").

- The replay fills them: `copy_of_landed` returns the reason and evidence
  of a skip it already decided on, and the pre-check that finds the top's
  copy already on the ref names that top only. Nothing they say changes
  a decision.
- Each batch attempt computes them afresh; an answer after a move whose
  outcome was unknown carries neither, and one rebuilt from a land id's
  record has `moved: true` and no `skipped`.
- A member that clashes with the head alone, while the whole stack without
  the members left out comes out empty against it, lands the stack as one
  empty copy of its top. The members above the clash were not looked at,
  and those the copy folds in are named nowhere, so that answer has
  `moved: true` and no `skipped`, rather than a list that looks complete
  and is not.
- They reach the answer through the land's facts, on the server that
  batched it; a forward relays the holder's answer as it is.
- A rebased `leep land` then needs no request to find what was left out;
  only the revert lookup (one 200-entry log request) runs, and only when
  something was left out.

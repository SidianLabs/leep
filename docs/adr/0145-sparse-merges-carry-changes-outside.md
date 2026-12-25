# 0145. Sparse merges carry the changes outside the prefixes
Status: Accepted
Date: 2026-12-25

## Context
A sparse working copy holds only its prefixes. When `leep merge`,
`cherry-pick`, `revert` or a land's conflict resolution stopped on a
conflict there, and the other side also changed paths outside the
prefixes, the command refused to start: the copy cannot write those
paths, and the commit that ends the operation builds its tree from the
base and the disk, so it would have left them out. Agents keep small
sparse copies, so a merge from `main` that touches a file outside them
needed a full checkout or a wider one first.

## Decision
- The clean changes outside the prefixes are not written. The operation
  records, when it starts, the prefixes and a list of those paths with
  `M` (written) or `D` (removed), for `leep status` and `leep diff` to
  show.
- Nothing stored decides what is committed. The commit that ends the
  operation asks the server again with the changeset ids the operation
  recorded (never ref names, which may have moved): `POST /v1/merge` of
  the base and the other side for a merge, `POST /v1/rebase` of the
  picked changeset, or of the stored inverse for a revert (an equal one
  is made again when an older record lacks it), for a pick or revert, and
  for a land the rebase of a one-changeset stack, else the merge of the
  target with the stack's tip. It adds the clean changes outside the
  prefixes to the commit. If they differ from the recorded list, it
  commits them and says so on stderr.
- The commit refuses, and commits nothing, when a conflict now lies
  outside, when the prefixes changed since the start (a path now inside
  was never written), and when the record is gone while changes outside
  are due. A conflict outside the prefixes is refused at the start, as
  before.
- A land's merge answers the land's own changes only when the stack starts
  where the target and its tip part. For a stack of several changesets
  that is checked against the merge base first, and a stack holding a
  merge of the target is refused with a way on, before anything is
  written.
- The record sits in `.leep/state.json` as `overlaying.sparse`
  ([FORMATS](../FORMATS.md), "Open sparse operations"), written only after
  the last file. An older leep reads any `overlaying` as a write that was
  cut off: it refuses every command but `--abort` and `checkout --force`,
  so it never commits the operation without the changes outside. A real
  cut-off has no `sparse` and stays one. The record is saved together
  with the operation it belongs to (a land's `resolving` included), and a
  save of the record with no merge, pick or land resolution open is
  refused, so a stop between two saves cannot leave the record alone.
- The commit compares the prefixes with the record before anything else,
  so prefixes removed by hand are refused too. A land whose record says
  nothing lies outside is taken as it is: its ids are fixed. A restack's
  picks never carry changes outside (its stops refuse them), so its
  commits ask for nothing.
- A land's resolution is not an operation other commands refused before,
  since in a full copy every change is on disk. In a sparse copy with
  changes outside it now is: commands that check for an operation in
  progress refuse, naming the land and its two ways on (`leep commit`, or
  `leep reset --hard --force` to the stack's old tip), so a sync or a
  stash cannot drop the record. With nothing outside, nothing changes.
- `leep stash pop` and `apply` refuse a stash that changes paths outside
  the prefixes, naming them: no commit ends a stash, so those changes
  would be lost with it.

## Consequences
- A sparse copy's merge commit has the tree a full copy's has, and for a
  merge the same id (checked on a 1,461-file repository with the store
  profile, 113 files).
- The commit makes one more request to the server, and two for a land of
  several changesets.
- `sync` and `restack` still refuse clean changes outside the prefixes when
  they stop on a conflict: nothing commits there to carry them.
- No API, changeset or server change.

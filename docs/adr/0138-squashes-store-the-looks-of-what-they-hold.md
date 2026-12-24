# 0138. Squashes store the looks of what they hold
Status: Accepted
Date: 2026-12-23

## Context
A land leaves out a stack member that is the server's copy of a change
the head has, unless the member's own parent already holds that change
(ADR 0135, amended). The parent walk compares every changeset it reads
with the change's author, timestamp and message, its *look*: every server
copy keeps its original's three. A squash (ADR 0129) holds the changesets
of the tip it squashed outside its own history, under its own message, so
the walk now also reads what each squash's `squash-of-v1` row names.

Those changesets are a review ref's commits. Deleting a review ref after
it landed is the normal end of a review, and changeset gc then sweeps its
commits while the squash stays. The walk can no longer read their looks.
Answering "unknown" replays the member: a squash that has nothing to do
with the change makes the land put back a change the head reverted.
Answering "no" loses the change when the squash did hold it. Neither is
right, so the squash has to carry the looks itself.

## Decision
- A new derived kind, `squash-looks-v1`, keyed by the squash, value
  postcard `SquashLooks { looks: Vec<[u8; 8]> }`: the look of each
  changeset the squash's `squash-of-v1` row holds, in the row's order.
  `squash-of-v1` is unchanged. A looks row whose length differs from the
  holds is damaged and read as absent.
- The look is `changeset_look(author, timestamp, message)`: the first 8
  bytes, little-endian, of `Hash::of_object("changeset-look",
  postcard((author, timestamp, message)))`, a blake3 hash. It is the same
  on every build; golden tests pin the bytes and one value. The land's
  in-memory looks use the same function, so stored and read looks
  compare. Two different looks that collide count as alike, which only
  replays a member.
- It is written in the same store write as the `squash-of-v1` row, only
  when that write inserts the squash: by `create_squash` for a checked
  claim, and for the copy a land makes of a squash, which takes the
  original's looks row. A squash of a squash takes the looks of what the
  inner squash holds from the inner squash's looks row, since those
  changesets may be swept already, and reads the rest. If a look can be had
  from neither, the squash gets no looks row.
- The parent walk takes a held changeset's look from the row. A changeset
  that is neither stored nor in a looks row (a squash made between ADR
  0129 and this one, once its review ref was swept) still answers
  unknown, and the member replays.
- The sweep deletes the row with its squash (`WRITTEN_WITH_CHANGESET`,
  `PER_CHANGESET_KINDS`). Backups copy it with every derived row. A copy
  of a squash whose original has no usable looks row reads the looks
  again, like a new squash.
- `verify` checks that each row decodes, that its squash has a
  `squash-of-v1` row with as many held changesets, and, with `--full`,
  that each held changeset still stored has the listed look. A problem is
  `bad_attestation`. A squash without a looks row is not reported. A looks
  row whose squash is not stored is stale and counted as skipped: a server
  older than this one sweeps the squash without it, and a sweep can delete
  the squash while `index-squash-holds` writes its row.
- `repair` neither rederives nor drops it (`Rederive::No`,
  `DropPolicy::Refused`): the swept changesets cannot be read again.
- `leep-server index-squash-holds` also writes the looks row of every
  squash that lacks one, or whose row is damaged, when every look can still
  be had, and then deletes the looks rows whose squash is not stored. It
  prints how many it wrote and removed, how many squashes stay without one
  and how many `squash-of-v1` rows it passed over because they do not
  decode. A server older than this one writes no looks row, for its
  squashes or for the copies its lands make, so the command is run again
  once the last older server has stopped; it can be run any number of
  times.

## Consequences
- Up to 8 KB more per squash (1,000 held changesets), written once.
- A land reads `squash-of-v1` and `squash-looks-v1` in one batched call
  per 256 changesets a parent walk meets, once per land: the rows are kept
  for every member of the stack.
- A squash made by a server between ADR 0129 and this one has no looks
  row until `index-squash-holds` runs, and none after it if a held
  changeset was swept first. A land through such a squash replays a member
  it cannot judge.
- A squash made by a server older than ADR 0129 has no row of either kind
  and stays an ordinary changeset to the walk.
- A copy that an older server made of a new squash has no looks row, and
  if the squash's held changesets are swept before `index-squash-holds`
  runs, a land through that copy still answers unknown and replays.
- `index-squash-holds` goes on while each pass writes a row and leaves
  another squash without one, so while older servers keep landing
  squashes beside it, it has no upper bound; it ends once they stop.
- A land whose parent walk meets copies of squashes without looks rows
  reads up to 1,000 held changesets for each. Measured once: 50 such
  copies of squashes holding 1,000 each cost 935 batched store calls and
  about 0.4 s cold (0.3 s warm) on in-memory stores, well inside a
  replay's 30 s budget (`REPLAY_BUDGET`).

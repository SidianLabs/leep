### A squash records what it holds
- **Added.** `POST /v1/changesets?squash_of=T` claims that the changeset is a
  squash of `T`. The server checks the claim (one parent, in `T`'s history,
  `T`'s tree, at most 1,000 changesets held) and keeps it in a
  `squash-of-v1` row written only by the write that first stores the
  changeset, and for the copy a land rebases it into. A claim that does not
  hold is a 400 and stores nothing. The answer names the kept claim in a new
  optional `squash_of` field (ADR 0129, first part; merges do not read the
  rows yet).
- **Added.** `leep land --squash` sends the claim, and says on stderr when
  the server did not keep it, also under `--json`.
- **Added.** `MetaStore::put_changesets_with_derived_if_new`, for rows a
  batch writes only with the changesets it inserts, under the rule of the
  single write: a stored changeset's row never changes, and a row left by a
  deleted changeset is replaced when it is stored again. `verify` checks
  `squash-of-v1` rows; `repair drop` refuses them; the changeset sweep
  deletes them with their changeset.

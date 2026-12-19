### A tree node missing below a changeset is a 500, not a 404
- **Changed.** A tree node missing below a changeset that exists (damage,
  or a read that lost a lazily created tree) answers 500 `internal` with the
  request id, and the server logs it as a WARN under that id. It used to
  answer 404 `not_found`, which reads as "no such changeset" and was not
  reported. A missing changeset, ref or path, and a blob a client asks for
  by hash, still answer 404. A blob a client names in a changeset it creates
  still answers 400 `missing blob`.
- Any route that reads a changeset's tree can answer this 500; for example
  `POST /v1/changesets`, `/v1/merge`, `/v1/rebase`, `/v1/land`, and
  `GET /v1/tree`, `/v1/files`, `/v1/file`, `/v1/log`, `/v1/diff`,
  `/v1/blame` and `/v1/search`.
- `leep land` resends a land that answers 500 up to three times with the
  same land id, as for any server error. A missing tree answers the same
  each time, so the land fails after about four seconds; before, the 404
  failed at once.
- **Not covered.** An ancestor changeset missing below a stored one (a
  parent read by a log, blame or history walk), and a ref whose changeset
  is gone, still answer 404 `not_found`.
- **Tests.** A tree node deleted below a stored changeset answers 500 with
  the WARN line; a missing changeset and path still answer 404. The
  messages are built and classified in one place
  (`Error::missing_tree`, `Error::missing_named_blob`,
  `Error::is_internal_missing`), so a reword cannot split them.

### A tree node missing below a changeset is a 500, not a 404
- **Changed.** A tree node missing below a changeset that exists (damage,
  or a read that lost a lazily created tree) answers 500 `internal` with the
  request id, and the server logs it as a WARN under that id. It answered
  404 `not_found`, which reads as "no such changeset" and was neither
  retried nor reported. A missing changeset, ref or path, and a blob a
  client asks for by hash, still answer 404. Routes that read a
  changeset's tree can now answer this 500: `POST /v1/changesets`,
  `/v1/merge`, `/v1/rebase`, `/v1/land`, and `GET /v1/tree`, `/v1/files`,
  `/v1/file`, `/v1/log`, `/v1/last-change`, `/v1/diff`, `/v1/blame`,
  `/v1/search`, `/v1/context` and `/v1/changesets/{id}/review-status`.
- **Tests.** A tree node deleted below a stored changeset answers 500 with
  the WARN line; a missing changeset and path still answer 404.

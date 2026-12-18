### An HTTP API reference
- **Added.** `docs/HTTP-API.md` lists every `/v1` endpoint, grouped by area
  (changesets and blobs, refs and lands, review, sessions and notes, events,
  auth, admin), and every error code and JSON type. It is made from the
  comments in `leep_core::api`. A test fails when the file differs from what
  the comments make, when a `/v1` route has no row in the endpoint tables or
  a row has no route, and when an error code
  is missing from its error table or listed with a status its comment does
  not name. The statuses and wording of each row are not checked against the
  server.
- **Fixed.** Those comments now list the three `/v1/auth` endpoints and six
  error codes they lacked, 422 instead of 400 for `needs_review` and
  `not_signed`, which the server has answered since ADR 0085, the statuses
  `POST /v1/auth/github` and `login_unavailable` can answer, the daily note
  limit, and `promote` among the reserved ref-log labels.

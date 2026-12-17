### An HTTP API reference
- **Added.** `docs/HTTP-API.md` lists every endpoint, error code and JSON type.
  It is made from the comments in `leep_core::api`, and a test fails when it,
  a route or an error code is missing or out of date.
- **Fixed.** Those comments now list the three `/v1/auth` endpoints and six
  error codes they lacked, and 422 instead of 400 for `needs_review` and
  `not_signed`, which the server has answered since ADR 0085.

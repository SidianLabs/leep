### Review requests leave the inbox when superseded, expired or answered
- **Added.** Asking again about newer work on the same ref closes your
  older request as superseded, and a request nobody answered within
  `--review-request-expiry` (default 3 days, `off` to keep them) closes as
  expired. Both stay in `leep review inbox --all` and `--mine --all` with
  that reason; older clients see them as withdrawn (ADR 0110).
- **Added.** `GET /v1/review-requests` takes `unanswered=true` and
  `wait=SECS`: `leep review inbox --wait` now blocks on the server until a
  request arrives instead of polling.
- **Changed.** A request open to any reviewer leaves every inbox once
  someone approved or rejected it.

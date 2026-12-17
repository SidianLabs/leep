### Review requests show whether they were approved or rejected
- **Added.** `GET /v1/review-requests` entries carry `outcome`
  (`pending`, `approved`, `rejected`) and `verdicts` (each reviewer's
  verdict with its comment and time), so a request says how its review
  went (ADR 0121).
- **Changed.** `leep review inbox` and `leep review show` lead an open
  request with `approved` or `rejected` once its reviewers have answered,
  and print each reject's reason under it (`rejected by bo: REASON`). The
  MCP inbox says `[open, approved]`. A verdict still does not close a
  request: it stays `open` in `--json` until it lands or is withdrawn.

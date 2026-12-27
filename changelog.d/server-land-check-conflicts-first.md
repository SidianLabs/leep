### A land check can answer conflicts before a review refusal
- **Added.** `POST /v1/land/check` takes `conflicts_first: true`. A land
  refused for review whose first blocker waits for an approval, and that
  would also conflict, then answers with the conflicts, with the refusal
  beside them in `refused: {code, error}`, so one round fixes both. Every
  other answer is unchanged, and a request without the field is answered
  as before. The server lists `land-check-conflicts-first` in
  `GET /v1/ready`. A land itself never does this (ADR 0060, amendment of
  2026-12-27).

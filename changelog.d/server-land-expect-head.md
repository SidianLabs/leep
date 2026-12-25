### A land can name the head it expects
- **Added.** `POST /v1/land/expect` lands only when the target ref is where
  `expect` says: `{"head": "<id>"}` or `"absent"` (ADR 0141). Otherwise it
  answers 409 `head_moved` with `retry: false`, and nothing is stored. The
  head is compared after the land id's record, so a resend gets its
  recorded answer, and before the land policy. `expect` needs a `land_id`.
  Every answer of the route carries `Leep-Land-Expect: 1`, and
  `GET /v1/ready` lists `land-expect`.
- **Added.** `POST /v1/land/check` compares `expect` in the same way, and
  its answer has `expect_checked: true`.
- **Added.** A land lease now records `land-expect` in its meta. A follower
  forwards a land with `expect` only to a leader whose lease says that.
  Otherwise, or when the leader does not have the route, it answers 503
  with `Leep-Refused: land-expect`, and nothing lands.

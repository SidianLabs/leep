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
  `leep_land_expect_refused_total` counts these refusals, and
  `LeepServerErrors` and `LeepLandErrors` subtract them.
- **Changed.** `LeepLandErrors` counts 5xx on `/v1/land/expect` as well as
  on `/v1/land`. A balancer rule that sends lands to one instance must name
  both paths: a rule on the exact path `/v1/land` lets lands with an
  expected head reach any instance.
- **Fixed.** `LeepLandErrors` stayed quiet for good after the first land
  refused for admission, missing a first 5xx weeks later. A new 5xx series
  other than 503 now always pages, and a new 503 series is left out only
  while lands were refused in the last 15 minutes. Rule tests are in
  `deploy/prometheus/leep-alerts.test.yml` (`promtool test rules`).

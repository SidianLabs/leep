### Review verdicts take request numbers and show rejection reasons
- **Fixed.** `leep review approve`, `reject` and `withdraw` take a review
  request (`#7`, or `7` when such a request exists) as `review show`
  does, instead of answering `not found: revision "7"`. Digits that are
  both a request and a different changeset's prefix are refused as
  ambiguous.
- **Fixed.** After a verdict, `now approved for REF` names the request's
  ref, not the working copy's; `--ref` picks another.
- **Added.** A rejection's reason shows in `leep review status`,
  `review show` and the `review inbox` rows it rejects
  (`rejected by bo: "needs a test"`), not only in `review list`.

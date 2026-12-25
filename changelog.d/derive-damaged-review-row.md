### A review that cannot be read no longer counts as no review
- **Fixed.** Under `--require-review`, a review row that did not decode
  counted as absent. One approval beside a damaged rejection was then
  accepted, and a damaged newer rejection let the same reviewer's older
  approval of an earlier copy carry. Such a row now stands as a rejection:
  the land is refused with a 422 `needs_review` naming the reviewer ("has
  a review by R that cannot be read; R must give it again"), and a new
  verdict settles it. The review status, the review list, review
  requests and the carry of verdicts to copies read it the same way. A
  missing row is still no review.
- **Tests.** A signature row that does not decode is refused as
  `not_signed`, and long runs of damaged and missing ancestry and root
  tree rows in turn are read with a call depth that does not grow.
- **Docs.** ADR 0011 says what a damaged review row does, and what cannot
  be seen: a delegated reviewer whose roster row does not decode. The
  roadmap's damaged-row line and the damaged-rows metric's description are
  corrected.

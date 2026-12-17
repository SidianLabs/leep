### A land reads the reviews that exist, not every possible reviewer
- **Added.** Each review is stored with a row that lists it by changeset (ADR
  0128). `leep-server index-reviews` writes the rows for older reviews and lets
  lands, `review-status` and review request listings use them, so their cost no
  longer grows with the number of reviewers. Which verdicts count is unchanged.
- **Upgrading.** Run `leep-server index-reviews` once, after every server runs
  this version. It locks older servers out: they can no longer post reviews, and
  on SQLite cannot write at all. `leep-server index-reviews --undo` lets them
  back in. Without the command everything works as before.
- `verify --full` finds a review that has no row, and `repair drop --kind
  review-by-changeset-v1` goes back to looking every reviewer up.

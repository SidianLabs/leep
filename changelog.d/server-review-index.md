### A land reads the reviews that exist, not every possible reviewer
- **Added.** Each review is stored with a row that lists it by changeset (ADR
  0128). `leep-server index-reviews` writes the rows for older reviews and lets
  lands, `review-status` and review request listings use them, so their cost no
  longer grows with the number of reviewers. Which verdicts count is unchanged.
- **Changed.** Upgrade note: run `leep-server index-reviews` once, after every
  server runs this version. It locks older servers out: those that check store
  features refuse to start, and any still running cannot post a review on
  Postgres, nor write at all on SQLite. `leep-server index-reviews --undo` lets
  them back in; keep this version installed until it has run. Without the
  command everything works as before.
- **Added.** `verify` reports a review that has no index row
  (`missing_review_index`, with `--full`) and an index row whose review is not
  stored (`stale_review_index`). `repair drop --kind review-by-changeset-v1`
  removes the index, and lands go back to looking every reviewer up.

### A damaged rebased-origin row fails only the lands it concerns
- **Fixed.** A `rebased-origin-v1` row that does not decode in a ref's
  last 1,024 changesets failed every non-fast-forward land onto it. Now only
  a land whose changeset, stack member or their chains the row's copy names
  in `leep.rebased_from` (or, without a claim to follow, that it looks like)
  is refused with a 400 naming the row and the repair; other lands go on,
  and the row is logged and counted once
  (`leep_land_damaged_origin_rows_total`). `leep sync` and `leep rebase`
  get the same 400 for such a row.
- **Added.** `leep-server repair rebased-origin` rewrites such rows from
  their copies' `leep.rebased_from`; rows that decode are left alone.

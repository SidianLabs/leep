### A damaged rebased-origin row no longer fails review requests or context packs
- **Fixed.** A `rebased-origin-v1` row that does not decode made closing
  review requests after a land fail, ended the listing's search for
  landed requests early, and dropped the history section of a context
  pack. These now go past the row, log it and count it once in
  `leep_land_damaged_origin_rows_total`. A request that only the row
  could close stays open; `leep-server repair rebased-origin` repairs the
  row. The review judgement for a land still fails on such a row.

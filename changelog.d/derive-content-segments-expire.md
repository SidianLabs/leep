### Code search segments expire at rest
- **Changed.** A `content-v1` derived segment is rewritten without its
  dead values (search rows retention no longer keeps, values of a column
  `repair drop` cleared) once they take a third of its bytes, weighed in
  bytes of its data blob rather than counted, or once they have taken at
  least 64 KiB and 5% of it for `--derived-segments-expire-after`
  (`LEEP_DERIVED_SEGMENTS_EXPIRE_AFTER`, default `1d`; `off` keeps the
  third rule alone, and expires no keyframe or directory filter), so a store at rest gives back what lapsed from the search
  retention window within about a day (ADR 0109). New metrics
  `leep_derived_segment_expiries_total{trigger}` and
  `leep_derived_segment_dead_bytes`.
- **Changed.** Code search keyframes in `content-v1` segments are left out
  once no stored patch has named them for
  `--derived-segments-expire-after` (a day by default) and they have no
  row; retention's directory filter backfill derives a filter again when
  it is a patch on a keyframe that is gone (ADR 0109).
- **Changed.** Directory filters no head in the search retention window
  holds are removed at rest, root first, once per
  `--derived-segments-expire-after`: their rows (mode `retire`) and their
  values in `content-v1` segments (one manifest swap, only of segments whose
  dead filters take 64 KiB and 5% of them, at most 16 MiB a round), so a
  stored filter still means its subtree's are at every step; a round a
  moving ref ends before it stores anything is tried again within the
  hour; with `--derived-segments
  off`, search retention deletes their rows the same way. Retention's
  backfill checks every node of the current heads again after such a
  removal. New metrics `leep_derived_segment_filters_expired_total{place}`,
  `leep_derived_segment_filter_rounds_aborted_total{reason}`,
  `leep_derived_segment_filter_late_ref_moves_total` and
  `leep_derived_segment_age_clock_resets_total`, and retention outcome
  `expired` (ADR 0109).
- **Changed.** `leep-server verify` and `repair` count a directory filter
  row that is a patch on a keyframe no longer stored (`stale_patches`): a
  mismatch to repair when its tree is in the search window, else left
  alone, as searches read it (no filter). The window is retention's
  default of 14 days, not the server's `--search-retention`.
- **Changed.** `leep-server gc` warns when `--grace` is under two hours,
  twice the longest a derived segment pass holds a stored blob before
  naming it.

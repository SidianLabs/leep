### Code search segments expire at rest
- **Changed.** A `content-v1` derived segment is rewritten without its
  dead values (search rows retention no longer keeps, values of a column
  `repair drop` cleared) once they take a third of its bytes, weighed in
  bytes of its data blob rather than counted, or once they have taken at
  least 64 KiB and 5% of it for `--derived-segments-expire-after`
  (`LEEP_DERIVED_SEGMENTS_EXPIRE_AFTER`, default `1d`, `off` for the third
  rule alone), so a store at rest gives back what lapsed from the search
  retention window within about a day (ADR 0109). New metrics
  `leep_derived_segment_expiries_total{trigger}` and
  `leep_derived_segment_dead_bytes`.

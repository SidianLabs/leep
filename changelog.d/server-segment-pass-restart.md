### Derived segment passes start again after a panic
- **Fixed.** A derived segment pass that panicked stopped every later
  pass until the server restarted. Passes now start again after 2
  minutes, doubled for each pass that panicked since the last pass that
  completed, up to an hour. Each time,
  the server logs an error and counts it in
  `leep_derived_segment_passes_total{outcome="panic"}`.
- **Fixed.** A server whose start failed after its passes began (a
  metrics address in use, or an `--advertise-url` that does not reach it)
  ended without waiting for them, and a pass could panic as the runtime
  went. It now stops them and waits, as at a normal shutdown.
- **Fixed.** On Windows, the scratch copy of a backup's metadata snapshot
  could stay in the temporary folder after a backup or a check of one,
  because its connections were not closed before the copy was removed.

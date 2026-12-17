### `leep-soak` no longer fails its own GC
- **Fixed.** The soak's server deleted rows as soon as a derived segment held
  them, while its `gc` runs as another process that may use a list of
  segments up to 60 s old. GC then failed with `root_tree missing for ...`
  and ended the run. The soak now waits 75 s. A server outside the soak
  waits 10 minutes and was not affected.
- **Changed.** A soak stopped by a violation says so before its final
  checks, and its CLI agents ignore `LEEP_LAND_REQUIRE_REF`.

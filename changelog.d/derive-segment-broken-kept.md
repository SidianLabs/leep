### A segment found unreadable during a manifest refresh stays out
- **Fixed.** A derived segment whose data could not be read was dropped
  from the view until the manifest changed, but if that happened while the
  view was applying a manifest (loading another segment's index), the
  apply wrote back the segment list it had started from and the
  unreadable segment came back until the next refresh, failing its reads
  again. The apply now keeps out a segment marked broken meanwhile.

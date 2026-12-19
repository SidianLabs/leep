### A segment found unreadable during a manifest refresh stays out
- **Fixed.** A derived segment whose data cannot be read is left out of
  the view for the refresh interval (a minute) and then tried again. If
  that happened while the view was applying a manifest (loading another
  segment's index), the apply wrote back the segment list it had started
  from, and the unreadable segment came back at once, failing its reads
  again. The apply now keeps out a segment marked broken meanwhile, from
  the time of its mark, however long the apply took.

### Text merges have a cost limit
- **Fixed.** A merge, rebase or land that has to merge a file whose two
  versions differ in tens of thousands of lines no longer holds a CPU for
  up to half a minute. It is refused with an error that names the file
  (ADR 0122). Merges below the limit give the same results as before.
- **Added.** `leep_text_merges_refused_total` counts the refusals.

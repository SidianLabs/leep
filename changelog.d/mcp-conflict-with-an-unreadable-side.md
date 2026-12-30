### A conflict report names a side it could not read
- **Fixed.** When the content of one side of a conflict could not be read,
  `leep_commit_and_land` and `leep_merge` failed after the conflict was
  recorded, so the agent never got the `conflict_id`. The report now comes
  all the same: that side has `unreadable`, the reason, in place of `text`,
  and the guidance says how to read it before resolving. Reading the
  sides takes at most 30 s in all, 10 s of it for reads that fail. Once the
  server does not answer, or still answers 429 after the retries, the other
  sides are not asked for, and the report says so.

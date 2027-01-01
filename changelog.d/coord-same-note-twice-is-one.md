### The same note sent twice is kept once
- **Fixed.** A note written again after its answer was lost no longer
  makes a second note. The server answers a note that repeats one the
  same principal wrote in the last 10 minutes (same kind, anchor,
  revision, lines, title and body, in the same session or with none,
  the first still open, no `supersedes`) with the first note and
  `"repeat": true`. Nothing is written and no limit is counted.
  `leep note add` says the note was already written. After a note that
  may have been written, its hint now says that the same command again
  within 10 minutes is answered with that note, not that it makes a
  second one. Two such writes at the very same moment can still make
  two notes (ADR 0098, section 13).

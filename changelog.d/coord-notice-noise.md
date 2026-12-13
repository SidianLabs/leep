### The CLI says each overlap notice once
- **Changed.** In a working copy, `leep` prints an overlap notice only the
  first time it meets it: `.leep/notices.json` remembers what was shown, so
  commands, new sessions and other servers no longer reprint the same 5-8
  notices. A higher level is still printed.
- **Fixed.** `leep who --overlaps` (and `leep context`) no longer prints each
  overlap twice, as a row on stdout and as a notice on stderr, and marks it
  shown for later commands.
- **Fixed.** `leep who PATH` and `leep commit` print only notices about their
  paths; the others wait (up to an hour) for a command about them.

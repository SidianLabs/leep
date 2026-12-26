### Long waits and empty answers say so
- **Changed.** A request with no answer after 10 s says on stderr that it
  is still waiting, and after how long it gives up, every 10 s, on a
  terminal and never with `--json`; a land against a hung server was
  silent for up to five minutes. A long poll (`leep watch`, `leep review
  inbox --wait`) says nothing for the time it asks the server to wait.
- **Changed.** `leep log --path PATH` that finds nothing in a whole answer
  says so on stderr, with where paths start from, so a misspelled path no
  longer looks like one with no history. Not with `-n 0`, `--after`, or
  an answer `--stale-ok` took from an older changeset.
- **Fixed.** `leep review approve N` (and `reject`, `withdraw`, `show`)
  with a number that is neither a request nor a revision said `not found:
  revision "N"`; it now says there is no review request #N, still as "not
  found" (exit 4).
- **Fixed.** `leep-server gen-signing-key --help` no longer lists the
  store options, which it does not use.

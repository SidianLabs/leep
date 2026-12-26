### Long waits and empty answers say so
- **Changed.** A request with no answer after 10 s says on stderr that it
  is still waiting, and when it gives up, every 10 s, on a terminal and
  never with `--json`; a land against a hung server was silent for up to
  five minutes.
- **Changed.** `leep log --path PATH` that finds nothing says so on
  stderr, with where paths start from, so a misspelled path no longer
  looks like one with no history.
- **Fixed.** `leep review approve N` (and `reject`, `withdraw`, `show`)
  with a number that is neither a request nor a revision said `not found:
  revision "N"`; it now says there is no review request #N.
- **Fixed.** `leep-server gen-signing-key --help` no longer lists the
  store options, which it does not use.

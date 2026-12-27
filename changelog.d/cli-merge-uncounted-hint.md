### A conflicted merge says when squashes were not counted
- **Changed.** When `leep merge` leaves conflicts and the server did not
  say that its merges count what squashes hold (ADR 0129), one line says
  so and points to "A branch stacked on a squashed branch" in
  docs/CLI.md; before, only a server that said it does not count got the
  line. `--json` adds `squashes_counted` (`false`, or `null` when the
  server did not say). A clean merge adds nothing.

### Notes anchor on the author's ref, not main
- **Fixed.** `leep note add PATH` without `--at` anchored the note at the
  default ref once the author's session had ended (as every land ends it),
  so the note never went stale against the author's later changes, and a
  note on a file that existed only on the author's ref was refused with a
  bare 400. It now sends the working copy's target ref and base as
  `at_candidates`; the server anchors at the first of those, the session's
  target ref and the default ref that holds the path.
- **Changed.** A path that none of them holds is refused with a message
  naming each revision tried (`POST /v1/notes`, still 400).

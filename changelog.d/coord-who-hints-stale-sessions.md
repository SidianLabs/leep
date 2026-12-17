### `leep who` hints: start a session, end stale ones, find quiet peers
- **Changed.** `leep who --overlaps` without a live session (no key, no
  session of the key, or one already landed, abandoned or expired) exits 4
  with `hint: start one: leep session start ...`. An ended session used to
  print `nothing overlaps session N` and exit 0.
- **Changed.** `leep who --overlaps` leaves out overlaps with your own
  principal's idle sessions (left over from earlier runs or tokens) and
  counts them in a `hidden:` line that names them and `leep session end N`;
  `--own` shows them. Your other active sessions are marked `(another
  session of yours: ...)`. Without a tokens file (`anonymous`) nothing is
  hidden. `--json` still prints the server's answer unfiltered.
- **Added.** `leep who --quiet` lists peers who went quiet: live sessions
  not heard from for 10 minutes or more. Every `leep who` line now says
  when the session was last seen (`(seen 2h 14m ago)`) and marks your own
  other live sessions, a quiet one with `leep session end N`.

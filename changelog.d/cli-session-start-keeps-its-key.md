### A session start or note that may have been done says so
- **Fixed.** `leep session start` keeps the key it makes in the working
  copy before it asks the server. Before, the key was kept only once the
  server answered, so after a lost answer the same command made a new
  key and a second session. Now it sends the same key again, and the
  server goes on with the session of that key. A start that was never
  sent, or that was refused before anything was done, takes the key back
  out: a 4xx other than 408, a 429 or 503 with `Leep-Refused`, or an
  answer below 500 from something in front of the server (a gateway's
  401, 403 or 404, or its redirect to a login page).
- **Fixed.** A server error (500 or more, without `Leep-Refused`) may
  follow work done, for example when the server's database answer to a
  commit was lost. `leep session start` keeps its key after one, and it
  and `leep note add` say that the server reported an error and the
  session or note may or may not have been made, not that nothing
  happened. A 408 is told the same way, as the server stops a request
  at its time limit wherever it is. Branch and ref writes draw the same
  line, now one rule in the CLI.
- **Fixed.** `leep session end` with a kept key that names no session on
  the server forgets the key, so the working copy is clean again, and
  says that no session was ended (exit 4).

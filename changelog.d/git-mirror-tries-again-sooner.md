### The git mirror tries again sooner
- **Fixed.** A mirror that cannot reach the server at start (no
  connection, a host name that does not resolve, a TLS failure) or gets
  502, 503 or 504 from it now waits for it instead of exiting, pausing at
  most 15 seconds between tries, and `POST /poke` ends a pause.
  `status.json` and `mirror status` show `waiting` with the server address;
  a mistyped `--server` host waits too, and the log says to check it.
  `--once` waits at most 60 seconds. Any answer from the server itself,
  such as a refused token or a wrong setting, still exits at once.
- **Fixed.** `POST /poke` now also tries refs in error or backing off again
  at once, and refusals while Leep keeps moving count one failure per
  backoff step instead of one per land.
- **Fixed.** A push the remote took whose answer was lost is counted done
  once the remote ref reads the pushed commit, instead of failed.
- **Fixed.** A remote ref held by a left-behind lock file gets its own
  message and is tried again every `--git-poll` or at a poke, for mirrored refs,
  diverged branches and land branches alike, instead of being reported as
  a refusal with backoff.

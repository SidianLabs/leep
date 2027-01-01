### The git mirror tries again sooner
- **Fixed.** A mirror that cannot reach the server at start, or gets 502,
  503 or 504 from it, now waits for it with the loop's backoff instead of
  exiting; `status.json` and `mirror status` show `waiting`. `--once`
  waits at most 60 seconds. A refused token or a wrong setting still exits
  at once.
- **Fixed.** `POST /poke` now also tries refs in error or backing off again
  at once, and refusals while Leep keeps moving count one failure per
  backoff step instead of one per land.
- **Fixed.** A push the remote took whose answer was lost is counted done
  once the remote ref reads the pushed commit, instead of failed.
- **Fixed.** A remote that could not lock or write the ref gets its own
  message and is tried again every `--git-poll`, instead of being reported
  as a refusal with backoff.

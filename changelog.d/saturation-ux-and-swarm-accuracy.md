### Clearer answers under load, and a swarm that counts every refusal
- **Changed.** A person's land (sent with a `human` token) may wait behind
  one batch more than `--land-queue-batches` or `--land-queue-seconds`
  allows, so it still gets in while agents keep the ref's queue full. New
  counter `leep_land_admitted_priority_total`.
- **Changed.** `leep land` resends a refused land until 60 s of waiting in
  all, rather than at most five times, and says each wait in one line
  (`"main" is busy, so the land was not admitted (nothing was done);
  trying again in 1.3s (4s of 60s waited)`). When it gives up it says
  nothing landed and to run `leep land` again later.
- **Changed.** A read the server sheds and the client tries again prints
  one line on stderr the first time in a command (not under `--json`).
- **Fixed.** A land refusal says "1 batch", not "1 batches".
- **Added.** `HEAD`, `HEAD~1` and `HEAD^` are answered with a hint to use
  `@`, `@~1` or `@^`.
- **Fixed.** `leep-soak --swarm` counts every operation and refusal that
  ends while the measuring window is open, and takes `--token` (or
  `LEEP_TOKEN`), sent to the servers only, never to the metrics scrape.

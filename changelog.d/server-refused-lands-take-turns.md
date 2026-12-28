### Refused lands wait their turn
- **Changed.** A refused land's `Retry-After` is its turn, spread over the
  time the ref needs for the lands told to come back before it, instead of
  about 1 s for every one of them. A client that asks early keeps the turn it
  has (ADR 0156).
- **Changed.** `--land-queue-seconds` is `15s` by default, was `5s`: lands
  wait in line where they were refused. Set it to about half of the shortest
  land timeout among your clients (`leep` waits 300 s). `LeepLandSlow` and
  `LeepLandAdmissionRefusing` now fire at 25 s of waiting, not 15.
- **Changed.** `leep land` waits up to 5 minutes for a busy ref to admit a
  land, was 1 minute: the last of a large herd take several turns. It holds
  the working copy's lock meanwhile, and another command in that directory
  that needs it gives up after 10 s, as before.

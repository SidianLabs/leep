### A small change lands in one request
- **Added.** `POST /v1/submit` takes a change's files, its changeset and its
  land in one body and answers with the land's result (feature `submit`, ADR
  0150). It runs the same steps in the same order as the separate requests;
  a refused create or land says what was already stored. `stop_on_notices`
  stops the land for a notice whatever the notice headers say, and a repeat
  of a stopped request is stopped again.
- **Changed.** `leep_commit_and_land` and `leep commit` use it for changes of
  at most 256 KiB on a server that has it, and fall back to the separate
  requests otherwise. With a 40 ms round trip, 4,000 agents landing 64 at
  once take 9.2 s instead of 15.9 s; next to the server, 20,000 at 256 at
  once take 38 s instead of 42 s. `LEEP_SUBMIT=0` turns it off. After a
  404 or 405 for the path from a balancer, `leep-mcp` leaves it alone for a
  minute, then longer, up to an hour.
- **Changed.** `LeepLandErrors` counts server errors of submits as well as of
  lands. A balancer rule that sends `POST /v1/land` to one instance must send
  `POST /v1/submit` there too (OPERATIONS.md, "Several servers on one ref").
- **Fixed.** A land sent again after its answer was lost, and then refused
  (429, 401, 403, or not admitted), says that it may have been carried out and
  keeps its land id. `leep_commit_and_land` said that nothing was done, so the
  call it asked for could land the work twice. It now remembers such a land
  until it is settled, counts a 409 as one, and finishes it by its changeset on
  the ref and under the request it was made for.
- **Tests.** Framing, duplicates, conflicts, scopes, limits, rates, a failure
  after each step followed by a retry, lost answers, and older servers.

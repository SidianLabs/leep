# 0156. Refused lands take turns
Status: Accepted
Date: 2026-12-27

## Context
When 20,000 agents land on one ref at once, **a refusal brings everyone
back.** `Retry-After` was the time until the next slot frees, about 1 s, told to
every refused client. A run answered 60,000 to 99,000 refused lands, 3 to 5 a
change.

An earlier experiment refused lands earlier to save their cost. It landed 11
to 19% fewer: a short queue makes small batches. So the queue must stay deep
and fewer lands be refused; making each refusal cheaper does not help.

## Decision
1. **A refused land gets a turn.** The queue counts, per second of the next
   10, how many refused lands it told to come back then. A refusal takes the
   first second, from the next free slot on, with fewer than 1.5 times what
   the ref lands in a second (moving averages of lands and time per batch).
   The first refused are the first told to return. The factor keeps the queue
   from running dry when clients leave or come late (`leep` adds up to half
   as much again). A turn is 10 s off at most, unless the next slot is: with
   the half that clients add, whoever a full queue refused is back before its
   15 s of lands are done. With turns of up to 30 s the last lands of a herd
   were still away when the ref had nothing left to do. Those past the last
   second's room come back with the rest of it and take another turn.
2. **A land has one turn.** It is known by its land id, or its changeset
   without one. Asked for again before it, it is told the rest of the turn it
   has, so a client that ignores the header does not push everyone else back.
   Turns are not counted by token: one token is often a whole fleet, whose
   lands each need one. A person's land takes no turn: the headroom kept for
   it (ADR 0060) is no agent's, so it is told when the next slot there frees.
3. **A turn is a time to come back, not a reservation.** Admission still looks
   only at the queue's bound: a land that arrives while a slot is free goes in
   before one whose turn has come. A refused land can so be refused again, turn
   after turn, until its client gives up (`leep` after 300 s).
4. **`--land-queue-seconds` is 15 s by default** (5 s before, ADR 0068): half
   of the 30 s after which a client with a common request timeout gives up,
   as the agents of our load tests do (`leep` waits 300 s). The tuning advice
   has said the same for the bound in batches. The alerts on slow lands move
   from 15 to 25 s, since a full queue is load and not a fault.
5. **`leep land` waits up to 300 s for admission** (60 s before, ADR 0060),
   what it already waits for a land's answer. The last of a large herd take
   several turns, and gave up although theirs was near.

## Consequences
- 20,000 agents, one change each, all at once, default settings, server,
  PostgreSQL and clients on one machine of 8 CPUs and 8 GB. Medians of six
  rounds, before and after by turns:

  | seconds until | separate requests | one request (ADR 0150) |
  |---|---|---|
  | half are in | 52.8, now 51.7 | 50.7, now 48.9 |
  | 90% are in | 84.9, now 70.4 | 80.7, now 66.7 |
  | the last is in | 89.8, now 75.4 | 86.0, now 71.2 |

  The half is within the noise, the rest is not. Runs vary: the slowest of the
  twelve after took 87.8 s, the slowest before 95.4 s. At 3,000 agents, and at
  1,000 on 2 CPUs (ten rounds each), no point differs beyond the noise.
- Refused lands fell from 60,000 to 99,000 a run to 7,000 to 15,000 (eight
  runs each, 20,000 agents with connections of their own or a 30 s timeout).
  Refusals of the body budget, which this does not touch, are the larger part
  now: 17,000 to 69,000 in those runs, 19,000 to 98,000 before. Both together
  were 163,000 to 409,000 in the runs of the table, 222,000 to 409,000
  before: still 8 to 20 a change.
- A ref whose batches take 10 s or more spreads nothing: the next slot is
  then as far off as the latest turn, and everyone is told that, as before.
- The seconds are an estimate, not a bound on the wait. A ref whose first
  batch has not ended admits every land, and one whose recent batches were
  tiny counts on many more fitting than full ones will. Lands admitted then
  are not turned away later (ADR 0072), so a herd that arrives at a fresh
  server waits as long as it takes to land it: in the runs above 99 of 100
  were in 16 to 40 s after they first asked, turns included. A client with a
  shorter timeout sends the land again and is answered from its record
  (ADR 0057).
- The herd's requests wait inside the server, which takes memory. It is the
  number of them that counts, not the seconds: the server's peak was 1.1 to
  1.2 GB before and after, and `--max-connections` bounds it.

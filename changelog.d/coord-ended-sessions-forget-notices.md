### A server forgets the notices of a session it ended
- **Changed.** When a session ends on this server, by a land or an
  abandon, what the server told it and the `landed` walk it kept for it
  are forgotten at the first purge 5 minutes or more after the end, unless
  the session is told something or asks again before that. Until now they
  stayed for 30 minutes. A session revived by its next commit after a land
  keeps them and is not told again. A `landed` walk not asked for in 30
  minutes is now dropped at the next purge (ADR 0096).
- **Tests.** A session back soon after its land is not told again; one
  that stays away is forgotten with its walk and the gauge goes down; what
  a request running through the end keeps expires.

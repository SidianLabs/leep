### A server forgets the notices of a session it ends
- **Changed.** When a session ends by a land or an abandon, the server
  forgets which notices it told that session and the `landed` walk it
  kept for it, and `leep_notices_remembered_bytes` goes down with them.
  Sessions that never end no longer make the memory of every other one
  grow. A `landed` walk not asked for in 30 minutes is now dropped at the
  next purge (ADR 0096).
- **Tests.** An end by land and by abandon forgets the session, the gauge
  returns to its value before the session, and what a request running
  through the end keeps expires after 30 minutes.

### Fewer metadata reads after each land
- **Changed.** The hooks that run after a land (the land's notices, ending
  its session, the `ref.landed` event) reuse what the land already read
  instead of reading it again: the submitted changeset (read once by the
  land, not again by the notices and the session hook) and the head the
  land moved from (the event no longer reads up to 64 ref log rows to find
  it). Up to 3 fewer statements per land on SQLite and Postgres; answers
  and events are unchanged. With land coordination the server that
  runs the land runs its hooks, with the same savings.
- **Tests.** A land returns the head its move started from (each land of
  a batch its own, and a redone batch those of the attempt that moved) and
  the changeset it read; the event made from them lists the same paths as the
  one made from the ref log; the session hook ends the same session.

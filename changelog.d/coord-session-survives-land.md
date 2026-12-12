### A session declared again after a land keeps its work
- **Fixed.** Declaring a session again after a land ended it (`leep
  session start`, `leep_session_start`) no longer wipes its task key,
  target ref, base and touched paths: fields you leave out are kept, and
  the landed commit becomes the new base. A commit without a declaration
  still revives it fresh.
- **Fixed.** `leep_session_start` no longer clears scope and claims, or
  resets the target ref to `main`, when they are left out.
- **Changed.** `leep land` says the session may end with the land when
  the landed commit carries an agent session, and how to keep working.

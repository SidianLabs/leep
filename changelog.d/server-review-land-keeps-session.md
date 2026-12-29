### A land onto a review ref keeps the session
- **Changed.** A land onto a review ref no longer ends the lander's
  session: each round of review keeps its scope, claims, task key and
  touched paths, and the session's head follows a rebased copy. A land
  onto any other ref, such as the squash onto `main`, ends it as before.
  The land answer says `session_ended: false` for a land that kept it,
  and `leep land` then prints no "Session ... ends" line (ADR 0095,
  amendment of 2026-12-28); an older `leep` still prints it after a land
  onto a review ref. Review rounds no longer emit `session.ended` events
  or count in `leep_sessions_ended_total{state="landed"}`.

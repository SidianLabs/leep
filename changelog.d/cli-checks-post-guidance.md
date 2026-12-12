### Refused check posts say what to do instead
- **Changed.** When the server refuses `leep checks post` (HTTP 403, exit 1),
  the message now names the checks the token may post (or says it may post
  none), states that no token may post for a changeset it created, and
  points to the alternatives: ask CI, record local runs with
  `leep commit --agent-tests` (`LEEP_AGENT_TESTS`), or add a note.
- **Docs.** `docs/CLI.md` "For agents" explains why agents cannot post
  checks and how to record their own test runs.

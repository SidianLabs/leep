### A warning when two agent sessions share a working copy
- **Added.** A command that changes the working copy warns on stderr when
  a different agent session (`LEEP_AGENT_SESSION`) changed it in the last
  15 minutes: two agents in one folder see each other's edits as their
  own. It names the other session by the start of its key, never refuses,
  and says nothing when either command has no session key.
  `LEEP_SESSION_WARN=0` silences a command's own warning; its session is
  still recorded, so the other agent is still warned.

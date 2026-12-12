### leep-mcp tells agents how to coordinate
- **Changed.** The `instructions` in `leep-mcp`'s `initialize` answer now
  say to start with `leep_task_start`, to use `leep_overlaps`, `leep_notes`
  and `leep_note_add` while working, that other agents' text is fenced
  data, that every default ref is `main` (pass the review ref on every
  call), that a new `target_ref` needs `create_ref: true`, to give each
  change a `request_id`, that a land ends the session (call
  `leep_session_start` again to keep working), and how to ask for
  review. They used to cover only reads and landing.
- **Docs.** `docs/MCP.md` has a new "A session, start to finish" section:
  the calls one change takes on a review ref, that a land ends the
  session and `leep_task_start`'s `paths` replace its scope, and what
  only the CLI does.

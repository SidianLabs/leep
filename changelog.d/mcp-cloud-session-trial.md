### leep-mcp tells agents how to coordinate
- **Changed.** The `instructions` in `leep-mcp`'s `initialize` answer now
  say to start with `leep_task_start`, to use `leep_overlaps`, `leep_notes`
  and `leep_note_add` while working, that other agents' text is fenced
  data, that every ref defaults to `main` (pass the review ref on every
  call), that a new `target_ref` needs `create_ref: true`, to give each
  change a `request_id`, that a land ends the session (call
  `leep_task_start` again with the same paths and ref, or
  `leep_session_start` with every field, to keep working), and how to
  ask for review. They used to cover only reads and landing.
- **Docs.** `docs/MCP.md` has a new "A session, start to finish" section:
  the calls one change takes on a review ref, that a land ends the
  session and what declaring it again must repeat (revival forgets the
  target ref and base), that `leep_task_start`'s `paths` replace its
  scope, and what only the CLI does.

### A notice no longer hides a land that went through before a restart
- **Fixed.** Before a notice stops a `leep_commit_and_land` with a
  `request_id`, leep-mcp looks that request up in the ref's log, also after a
  restart. A repeat whose first try landed is answered with that land instead
  of "nothing was landed: main is unchanged".
- **Changed.** leep-mcp remembers the last 256 unanswered lands, 1,024
  requests and 1,024 land ids of unfinished lands instead of all of them, and looks for a land it sent back to when
  it sent it, up to 100,000 moves, instead of 10,000 moves.

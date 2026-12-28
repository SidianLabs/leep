### Notices say when they are about your own stacked work
- **Added.** An overlap notice about another session of your own
  principal whose commits are below or above yours, as the refs of a
  stack are, carries `stacked` with that session's target ref (ADR 0096,
  amendment of 2026-12-28); the level is unchanged. `leep` prints one line
  after such notices naming the refs, and `leep-mcp` names the ref in the
  notice. Within the notice bound; past it the notices come as before.

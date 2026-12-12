### Review lineage rule and stale sessions
- **Added.** An identity may not approve or reject a changeset created by
  itself, its ancestor or its descendant identity (delegated identities are
  named `<parent>/<name>`, ADR 0112); the review policy's
  `"lineage": {"siblings": true}` adds siblings. The creator is the
  server-recorded principal, not the `author` field. Refusals are 403
  `review_lineage` and name the rule (`(review lineage rule: ancestor)`);
  withdrawals are never refused. `leep review request --to` refuses the
  same reviewers up front, and default reviewers leave them out (ADR 0113).
- **Added.** `--session-stale-after` (`LEEP_SESSION_STALE_AFTER`, default
  `2h`, `off`): an idle session quiet that long is stale. It raises no path
  notices, claims included, and `leep who` lists it last as `[stale]`
  (`SessionEntry.stale`). Sessions of agents that died or moved on no longer
  warn everyone near their claims for a day.
- **Changed.** `leep who` and `leep who --overlaps` never suggest ending
  another session of your principal: it runs under another agent session
  key, which may be another agent sharing the token. `who --overlaps`
  hides overlaps with your principal's stale or ended sessions, no longer
  merely idle ones.
- **Changed.** `leep review inbox --mine` lists the open requests you made
  in the last day; `--since AGE` (`90m`, `24h`, `7d`, 0 for any age) sets
  the window and `--all` lifts it. `--wait` durations also take days (`2d`).

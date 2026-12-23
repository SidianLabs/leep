### Which copies a land skips
- **Changed.** A land skips a stack member that is the server's copy of a
  changeset the head already has only when the copy changes nothing, or
  when its own parent held neither that changeset nor a server copy of it.
  A copy made on a parent that had its original (a cherry-pick bringing
  back a change reverted since) lands or conflicts like any change. When
  the parent's history is too long to check, the member replays.

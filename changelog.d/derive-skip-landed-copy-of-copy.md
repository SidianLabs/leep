### Which copies a land skips
- **Changed.** A land skips a stack member that is the server's copy of a
  changeset the head already has only when the copy changes nothing, or
  when its own parent held neither that changeset nor a server copy of it
  (looked for in all of the parent's history that is not the original's,
  so a copy on a branch that forked early is seen). A copy made on a
  parent that had its original (a cherry-pick bringing back a change
  reverted since) lands or conflicts like any change; one made on a base
  that lacked it is skipped even if the ref reverted the original since,
  and `leep revert` of the revert brings the change back. When the
  parent's history is too long to check, the member replays.
- **Fixed.** A land no longer adds a second, empty copy of a change: a
  stack member that changes nothing, whose original is on the ref as a
  server copy (an older `leep sync` replayed a commit that had already
  landed), is skipped: a stack holding one goes to the slow path, where
  skips are decided. A member that changes files is never skipped through
  its original's copy.

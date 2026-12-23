### Which copies a land skips
- **Changed.** A land skips a stack member that is the server's copy of a
  changeset the head already has only when the copy changes nothing, or
  when its own parent does not hold the change: neither that changeset,
  nor what it was itself copied from, nor a server copy of any of them
  (looked for in all of the parent's history that is not the first
  original's, so a copy on a branch that forked early is seen). A copy
  made on a parent that had the change (a cherry-pick bringing back a
  change reverted since, even of the ref's own copy of it) lands or
  conflicts like any change; one made on a base that lacked it is
  skipped even if the ref reverted the original since, and `leep revert`
  of the revert brings the change back. When the parent's history is too
  long to check, the member replays: where the ref still has the change,
  an empty changeset with the member's message lands; where the ref
  reverted it, it comes back; where the ref changed those lines, it
  conflicts. A changeset of the parent's history with the original's
  author, time and message, which every copy keeps, counts as holding
  the change, so a copy is found even when one it was copied from has
  been swept (a review ref's changeset, after the ref was deleted) or
  was made by an older server; where that original's own history is
  then unknown, the parent's is read whole, within the same bound.
- **Fixed.** A land no longer adds a second, empty copy of a change in
  the common case: a stack member that changes nothing, whose original is
  on the ref as a server copy above the original (an older `leep sync`
  replayed a commit that had already landed), is skipped: a stack holding
  one goes to the slow path, where skips are decided. A copy on the ref
  below its original (a pick landed by fast-forward onto a short ref) is
  not looked for, and a second empty copy is still made; it changes
  nothing. A member that changes files is never skipped through its
  original's copy.

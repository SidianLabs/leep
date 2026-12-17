### Path scopes check merges and everything the target ref would gain
- **Changed.** For a caller with a path scope (`paths` on a token, ADR 0112),
  the check covers everything the target ref would gain that was made under
  the caller's root, down to what the target holds, or the default ref if no
  land policy applies to the target. A merge must hold what a clean merge of
  its parents does at every path outside the scope (ADR 0126).
- **Changed.** Newly refused with 403 `out_of_scope`, outside the scope: work
  that only a third ref holds; landing a branch that took the trunk in on a
  ref with a land policy that is behind the trunk; a merge that puts a path
  its first parent changed back to what the merge base and the second parent
  have; and a merge that keeps its first parent's version of a path the
  parents conflict on. More than 256 merges not checked before in one request
  are refused too.
- **Changed.** An agent's work on top of a changeset that a wider identity
  landed for it is no longer refused.

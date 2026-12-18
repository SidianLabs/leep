### A ref no longer moves to a copy that a sweep is deleting
- **Fixed.** With `gc --unreachable` running, a land that rebases could move
  the ref to a changeset the sweep then deleted. A rebased copy is not always
  new: `/v1/rebase`, or an earlier land that stored it and moved nothing, may
  have left the same one behind, and it may be old enough to be swept. The
  server now rescues such a copy before it moves the ref, or stores it again
  if it is gone. The same holds for `rebase-onto`.
- **Fixed.** A land sent again without a land id finds its earlier copy near
  the ref's head even when a long branch was merged since. The search used to
  follow the merged branch first and could give up before it reached the copy,
  and the change then landed a second time. `leep land` always sends a land id
  and was not affected.
- **Fixed.** `leep_land_batch_deadline_total` no longer counts a land whose
  server lost the ref's lease.

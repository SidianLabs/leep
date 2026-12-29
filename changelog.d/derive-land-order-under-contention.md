### Lands that need no merge go first
- **Changed.** A ref's next batch takes the waiting lands that need no merge
  first: a land based on a recent head that touches nothing changed since,
  such as a change redone on the newest head after a conflict, or a change
  elsewhere in the tree. When many clients change the same line, a redo then
  lands in the next batch instead of waiting behind every other client's
  stale land. A land that needs a merge is passed over at most twice. The
  answers are those of landing the batch's lands in the order they replayed
  (ADR 0157). New metric: `leep_land_taken_ahead_total`.

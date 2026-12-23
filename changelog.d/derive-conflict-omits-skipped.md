### Conflict answers of stacks with skipped members
- **Fixed.** A land that leaves out a stack member (a pick of a change the
  target reverted, say) and then stops on a conflict no longer hands back
  that member's change among the clean files to commit. A file a later
  member edited on top of it, and every path above or below it, comes
  back as a conflict between the target's version and the stack's, every
  difference marked, or without markers when one side has no file;
  `leep commit` waits for `leep resolve` then. The stack's side of such a
  conflict still holds the left-out change: where the target reverted or
  changed those lines since, they are marked as a difference, and taking
  the stack's side whole brings that change back; where the target still
  has it, both sides agree there and nothing is marked.
- **Changed.** A stack member that is a copy whose own rebased-origin row
  cannot be read is not left out: it lands or conflicts like any change,
  and a conflict below it is answered, where the land failed with an
  error before.

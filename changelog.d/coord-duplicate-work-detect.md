### Duplicate work is flagged when described in other words
- **Added.** A declared session is flagged `possible_duplicate` `by words`
  when its title, approach and task key share most of their telling words
  (at least 3, and half of the smaller set) with a live session's, not
  only when the wording is a near-copy (`by similar`) or the task key is
  the same. Plain words, area names and paths never count.
- **Changed.** `possible_duplicate` notices in the CLI (`leep session
  start`, `leep who --overlaps` and others) end with who to agree with
  before going on.

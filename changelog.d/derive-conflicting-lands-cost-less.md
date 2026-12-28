### A land that conflicts costs the server less
- **Changed.** A land of one changeset that conflicts is merged once, not
  twice, the price of a text merge (ADR 0122) is counted from the lines that
  differ, and small changes to files of up to a few thousand lines are merged
  without a change of thread. With 256 agents, a tenth of whose changes
  rewrote one line of a file of 2,570 lines, such a land took the server 1.0
  to 1.4 ms, 2.8 to 2.9 ms before this change, and the ref landed 19 to 29
  changes a second, 14 to 17 before. Prices, limits and what a merge gives
  are the same. One answer is new: a land of one changeset whose conflicting
  merges cost more than half of what one land may spend was refused with a
  400, as it paid for them twice, and now gets its conflicts.

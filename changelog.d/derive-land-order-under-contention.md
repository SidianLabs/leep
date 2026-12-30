### Lands that need no merge go first
- **Changed.** While a ref is answering lands with conflicts, its next batch
  takes the waiting lands that need no merge first: a land based on a recent
  head that touches nothing changed since, such as a change redone on the
  newest head after a conflict, or a change elsewhere in the tree. When many
  clients change the same line, a redo then lands in the next batch instead
  of waiting behind every other client's stale land. Among those lands, a
  change that lost to a conflict more often goes first, so a client that
  lost several times gets in before newcomers. No land is passed over
  more than twice. The work of choosing a batch is bounded under the
  queue's lock: a land with more than 32 changed paths, 4 KiB of path names
  or 32 KiB of hashing to check (a path twice, and each of its directories)
  keeps arrival order, and a batch's checks stop at 2 MiB. The answers are
  those of landing the batch's lands in the order they replayed (ADR 0157).
  New metric: `leep_land_taken_ahead_total`.
- **Tests.** `leep-contend` (in `leep-soak`) drives many clients changing
  the same line of one file against a running server and reports who
  landed, how long it took and where the time went.

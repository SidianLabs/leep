### A long land attempt keeps its ref's lease
- **Fixed.** With `--land-coordination on`, a server released a ref's lease
  30 s after the last land routed to it or the last batch attempt started.
  So one attempt longer than that, with no land behind it, lost the lease
  part way, and its lands were handed back and retried. While the ref's
  queue has a leader running, the lease now counts as used for up to 120 s
  after the attempt started, the longest an attempt can still move the ref,
  plus its commit.
  The 30 s count starts again when the leader stops. A leader that hangs
  still gives the lease up, 120 s after its attempt started.

### The repack walk keeps derived tree nodes encoded
- **Changed.** While it walks, a repack keeps the tree nodes of heads whose
  trees are not stored. It kept them decoded; it now keeps the encoding of
  the same nodes, at most 86 MiB. At that cap, on the store measured, they
  take about 125 MiB of memory instead of about 320.
  Each node is also encoded once, not at every read.
- **Added.** `leep_repack_walk_node_bytes`: what a running walk holds.

### The sweep keeps a copy's chain of originals
- **Fixed.** `gc --unreachable` kept only the first original of each
  rebased copy near a ref's head (ADR 0059, root 3). It now keeps the whole
  chain, up to 64 links, so a land can still tell that a change copied
  twice, through a review ref and then onto `main`, is already on the ref.
  The `gc --unreachable` report counts the same originals.
- **Added.** The sweep and the `gc --unreachable` report print how many
  `rebased-origin-v1` rows do not decode, when there are any. Each such
  row ends its chain.

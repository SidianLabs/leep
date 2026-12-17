### The git mirror stops repeating a merge the server refuses
- **Fixed.** With `--on-divergence merge`, a merge the server refuses as too
  costly was retried for as long as both sides stood still, and the ref
  showed an error. The mirror now asks once, reports `diverged` with the
  server's reason, and asks again when either side moves.

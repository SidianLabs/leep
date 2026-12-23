### Scale tests: a 100,000-file checkout and agents on separate branches
- **Added.** `leep-scale` (in `leep-soak`): `tree` writes a deterministic
  repository-shaped tree, `proxy` adds latency to a TCP link and counts its
  bytes, `measure` runs one command and prints its wall time, peak memory
  and the server's requests, peak memory and CPU, and `branches` runs many
  real `leep` agents, each on its own branch or all on one, then checks
  every branch and lands them all on one ref.
- **Added.** `scripts/scale-checkout.sh` and `scripts/scale-branches.sh`
  run them against a scratch server.
- **Docs.** PERFORMANCE.md, "Full checkout at 100,000 files", with the raw
  results in `docs/research/scale/`.

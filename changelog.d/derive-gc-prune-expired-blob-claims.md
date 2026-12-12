### Blob GC prunes expired claims
- **Fixed.** `blob-claim-v1` rows, written by every upload and every
  "present" answer to a dedup check, were never deleted, so they grew with
  every blob ever stored (about 6,000 rows, 0.9 MB on an aged store).
  `leep-server gc condemn` now deletes claims older than `--grace` plus
  `--fence`, which that run already ignores, each delete conditional on the
  value it listed so a claim refreshed meanwhile stays. The report prints
  `expired claims pruned`. No format or API change (ADR 0012, "Pruning
  claims").

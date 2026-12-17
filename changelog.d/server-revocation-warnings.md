### Revocations that cannot match are reported
- **Added.** At start and on each reload, the server warns about every
  `signed.revoked` entry that no token can have, with the likely intended
  spelling, and counts them in `leep_revocations_unmatchable`.

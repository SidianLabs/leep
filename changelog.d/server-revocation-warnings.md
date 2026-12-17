### Revocations that cannot match are reported
- **Added.** At start and on each reload, the server warns about every
  `signed.revoked` entry that no token can have, with the likely intended
  spelling where one exists, and counts them in
  `leep_revocations_unmatchable`. It also warns about a token id written
  without `jti:`.

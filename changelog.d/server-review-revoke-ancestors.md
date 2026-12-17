### Revoking a token by its id can end verdicts below it
- **Changed.** A `jti:<id>` in `signed.revoked` now also ends a name's stored
  review verdicts when the listed token is above the one the server holds for
  that name (of those it reviewed with, the one that expires last). To be sure
  of ending a name's verdicts, list the name, and always while an older server
  stores or judges reviews. The ids are in a new derived kind,
  `delegated-reviewer-ancestors-v1`, removed once its token has been expired
  for a day.
- **Added.** `leep-server verify` checks the rows that name delegated
  reviewers and the tokens above theirs.

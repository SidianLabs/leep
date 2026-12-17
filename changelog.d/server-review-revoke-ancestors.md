### Revoking a token by its id ends the verdicts below it
- **Changed.** A `jti:<id>` in `signed.revoked` now also ends the review
  verdicts of every token delegated from that one. The server records a
  reviewing token's ancestors in a new derived kind,
  `delegated-reviewer-ancestors-v1`, which older servers neither write nor
  read: list the name until every server is upgraded.
  A row is removed once its token has been expired for a day.

### Revoking a token by its id reaches the tokens below it
- **Changed.** A `jti:<id>` in `signed.revoked` now also revokes every token
  delegated from that one token. Child tokens carry their ancestors' ids in a
  new optional claim. Upgrade every server that issues or verifies tokens
  before relying on this, and list the name until then: older servers neither
  write the claim nor read it.

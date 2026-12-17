### Revoking a token by its id reaches the tokens below it
- **Changed.** A `jti:<id>` in `signed.revoked` now also revokes every token
  delegated from that one, as a name does. Child tokens carry their
  ancestors' ids in a new optional claim, which older servers ignore.
  Children issued before the upgrade are reached by name only, until they
  expire.

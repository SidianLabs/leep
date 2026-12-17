### Path scopes cover rebased copies
- **Fixed.** A path scope (`paths` on a token, ADR 0112) now covers the
  copies the server makes of the identity's changesets with `POST
  /v1/rebase`, as it covers the changesets themselves, until a ref holds
  them.

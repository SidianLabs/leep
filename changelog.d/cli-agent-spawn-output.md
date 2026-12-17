### `leep agent spawn` says what it made
- **Fixed.** `leep agent spawn` printed an empty name, `refs: any` and no
  expiry whatever it had made. It now prints the new identity's name, role,
  grants and expiry. The server always enforced the right grants; only the
  output was wrong. `--json` prints the server's answer, with the identity
  under `agent`.
- **Changed.** It no longer suggests `leep agent revoke`, which the server has
  refused since ADR 0119. It says when the token ends and who can end it
  sooner.
- **Fixed.** A revoked token is reported with the server's reason, instead of
  "unknown or revoked".

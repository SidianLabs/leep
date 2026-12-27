### Cancelled path history derivations leave nothing in memory
- **Fixed.** A path history derivation cut short, by an error or by a request
  that timed out or was cancelled, could leave decoded history nodes in
  memory until the server stopped, more with each one.

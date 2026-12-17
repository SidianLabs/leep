### The server warns about an exposed signing key file
- **Added.** At start and on each reload, the server warns when the
  `signing_key_file` can be read or changed by other accounts on the machine.
  Read access for its group is fine. Unix only.

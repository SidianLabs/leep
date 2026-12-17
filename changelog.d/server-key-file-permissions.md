### The server warns about an exposed signing key file
- **Added.** At start and on each reload, the server warns when the
  `signing_key_file`'s permissions let other accounts on the machine read or
  write it.
  Read access for its group is fine. Unix only.

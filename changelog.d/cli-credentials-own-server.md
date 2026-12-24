### Credentials go only to their own server
- **Changed.** A command sends each credential only to the server it
  belongs to: `LEEP_TOKEN` and `LEEP_EXTRA_HEADERS` to the one
  `LEEP_SERVER` names (else the working copy's, else the one the command
  names), the working copy's token to its server, and the agent token to
  the server `leep env set` recorded with it (`init` and `clone` hold back
  one that records none). `leep --server URL` or a stray `LEEP_SERVER`
  pointing elsewhere no longer receives them, nor does an `http` address
  receive what belongs to its `https` form. `--token` still goes wherever
  the command goes. What is held back is said once on stderr, by kind and
  address only, and named again in the hint of a 401 (`held_back` with
  `--json`). `leep auth status` sends `LEEP_TOKEN` and the headers to no
  saved server but the one `LEEP_SERVER`, the working copy or `--server`
  names.
- **Docs.** CLI.md, "Which credentials go where";
  ADR 0139.

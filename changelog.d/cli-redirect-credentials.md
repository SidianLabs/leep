### The CLI keeps its credentials at the server's address
- **Changed.** `leep`, `leep-mcp` and the git mirror no longer follow a
  redirect from the server to another address: the command fails and names
  it. `leep upgrade` still follows a release site's redirects; the token and
  the headers of `LEEP_EXTRA_HEADERS` stay at the server's address.
  Redirects on the server's own host and port, and from http to https there,
  work as before.

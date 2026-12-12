### Clearer errors for proxy refusals, unknown routes and blame of a missing path
- **Fixed.** A server host the HTTPS proxy refuses (its `CONNECT` answered
  403, 407 or another non-200, as a sandbox's network allow-list does) was
  reported as `cannot reach URL: error sending request`, exit 3
  (retryable), with a hint about leep-server, so agents retried forever.
  It now says the proxy refused the host, exits 1 (`retryable: false`)
  and hints at the network allow-list (or, for a 407, at proxy
  credentials), noting the proxy or server may be down if the host is
  allowed.
- **Changed.** leep-server answers an unknown route with an explicit
  fallback: `404 {"error":"no such endpoint: GET /path; the server may be
  older than the client","code":"not_found"}`, so it cannot be mistaken for
  a proxy's empty 404. Without a token it is still a 401.
- **Fixed.** `leep blame` of a path the revision does not have names the
  short changeset id instead of the full 64-hex one, with a hint that blame
  reads the server's copy at that revision, not the working copy.

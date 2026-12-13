### Extra request headers from LEEP_EXTRA_HEADERS
- **Added.** `LEEP_EXTRA_HEADERS` holds newline-separated `Name: value`
  pairs that `leep` sends on every request, for a server behind an access
  proxy such as Cloudflare Access. Values are treated as secrets: a
  malformed line is reported by its number, never its text.

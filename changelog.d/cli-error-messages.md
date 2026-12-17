### A missing token is no longer reported as "not found"
- **Fixed.** A request sent without a token that gets a 404 with no Leep
  error body (as a proxy in front of a server that needs a token answers
  anonymous clients) now fails as an authentication error, exit 1 and
  `--json` code `auth`, telling you to set `LEEP_TOKEN`, instead of
  `server returned 404 Not Found` with exit 4. With a token, such a 404
  keeps exit 4 and adds a hint to check the server URL.

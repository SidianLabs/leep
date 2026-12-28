### A page of files or of a diff reads what it returns
- **Fixed.** A page of `GET /v1/files` or `GET /v1/diff` read and built
  every directory after it, up to 1,024 of them, and then returned
  `limit` entries: its cost grew with what lay after the cursor. A page
  now reads about the directories its paths are in, sized from the
  directories seen so far, and builds only the entries it returns. On 2
  CPUs, a page of 5,000 of 293,000 files went from 116-197 ms to 5-15 ms,
  and a diff page of 1,000 of 50,000 without `renames=true` from 15-70 ms
  to 3-12 ms. A whole
  listing or diff without `limit` reads as before, in the same round
  trips. Items, order and cursors are unchanged.
- **Docs.** `docs/HTTP-API.md` says that each diff page with
  `renames=true` detects renames over the whole diff again.

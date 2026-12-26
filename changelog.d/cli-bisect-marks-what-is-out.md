### Bisect says when a mark is not of its candidate
- **Changed.** `leep bisect good`, `bad` or `skip` without a revision,
  after a `leep checkout` elsewhere during a bisect, marks what is checked
  out, not the candidate the bisect chose. It now says so on stderr,
  naming both, so the mark is visibly about the revision under test.

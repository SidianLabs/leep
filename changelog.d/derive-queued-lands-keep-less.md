### A queued land no longer holds its whole changeset
- **Changed.** Each land waiting in a ref's queue kept its decoded changeset
  for the hooks that run after it, which read only its `extra` metadata. It
  keeps just that and the id now. In one measurement, a test with 20 lands of
  5,000 files each, they held 10.4 MB before and 1.4 MB now, nearly all of it
  the one land being replayed. A land of a few files saves about 1 KB.

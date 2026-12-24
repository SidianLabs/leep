### The lazy-read allow list names no read site left to scope
- **Tests.** The tests that called the restricted merge, the search
  filter derivation and the git tree id on bare tree hashes now read under
  their changesets, so the lazy-read sweep's allow list holds only read
  machinery, recorded decisions and test helpers. New tests on a cold
  handle that refuses unscoped reads cover a rebase, a criss-cross merge,
  deriving search rows and a git commit id over unstored trees.

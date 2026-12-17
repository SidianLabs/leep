### Proposal: builds and tests on shared runners
- **Docs.** ADR 0124 (proposed, nothing built) plans how agents keep small
  sparse checkouts while shared, isolated runners build and test their work.
  It has measurements of what a sparse checkout saves and what it breaks:
  build output does not shrink, and cargo rewrites `Cargo.lock` unless every
  crate's manifest and entry files are there. A compile cache saves about a
  fifth of a cold test build's CPU, and running the tests costs more than
  building them.

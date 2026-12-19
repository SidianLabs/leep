### The lazy-read sweep passes again after the mark's root change
- **Tests.** The mark test that counts stored `root_tree` rows allows the
  rows of the anchor's ancestors that a lazily created tree's derivation
  stores (ADR 0069), and still refuses one for any changeset the mark
  computed. The no-op `Modify` test reads under its changeset, and the
  sweep's allowlist names the new apply frames as pass-through.

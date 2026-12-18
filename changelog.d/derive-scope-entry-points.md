### Reads of an unstored tree name their changeset
- **Fixed.** A GET of a file or a directory, a blame, a path log (also
  with `--follow`, and bounded while another process indexes), the owners
  a review status names, and a search the index does not cover yet could
  answer 404 ("not found: tree") for a changeset that exists. This
  happened when its tree, or its parent's, was created without its nodes
  (`--lazy-create-trees`) and the server's caches had dropped what built
  it. The same could fail a create on such a parent, and the index
  warmer's history derivation of a head on one. Each of these reads now
  runs under the changesets whose trees it reads, which can derive the
  tree again whatever the caches still hold.
- **Fixed.** Deriving a changeset's root tree row reads under its parent
  alone. Under a scope that named the changeset itself, a lost node of the
  parent's tree started the same derivation again, without end; with the
  reads above now scoped, a GET of a file whose root row this process had
  not seen could have reached it. A backup check under forced lazy
  creation hung there.
- **Changed.** A search filter derivation whose first parent's tree does
  not read (a damaged chain, or one longer than the limit) derives its
  rows whole instead of failing, and counts it in
  `leep_search_pred_unreadable_total`.
- **Docs.** ADR 0069 states the rule, its exception for root tree rows,
  and the fallback.
- **Tests.** One test per read, through a handle that did not make the
  commits, emptying its caches before every read of a stored node, single
  and batched; each fails without its fix. In a test build,
  `LEEP_TEST_REQUIRE_SCOPE=1` makes a node answered from the lazy caches
  while the task reads under no changeset an error that names the read
  (off by default until the land, merge and maintenance reads are scoped).

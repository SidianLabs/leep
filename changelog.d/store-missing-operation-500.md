### A metadata store that lacks an operation fails as a server error
- **Changed.** The `MetaStore` calls a store or a wrapper may lack (leases,
  review requests, land id lookups, store times, listing or deleting derived
  rows, deleting changesets) now refuse with a server error instead of a bad
  request, and so does a database whose schema predates store times or store
  features. A caller of the server sees 500 where such a call was reached,
  not 400. The review request endpoints still answer 400 on a store without
  review requests: the server asks first.
- **Added.** `MetaStore::supports_stored_at()`, which a backend outside this
  tree implements beside `changesets_stored_at` and a wrapper forwards. The
  derived segment compactor asks it instead of looking at the error.

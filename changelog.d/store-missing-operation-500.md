### A metadata store that lacks an operation answers 500
- **Changed.** When a metadata store or a wrapper around one does not
  provide leases, review requests, land id lookups, store times, listing
  or deleting derived rows, or deleting changesets, the call now fails as
  a server error (500) instead of a bad request (400). The request was
  fine; the server was built or configured wrong.

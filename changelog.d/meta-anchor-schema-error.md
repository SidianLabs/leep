### A note the database cannot hold yet is a server error
- **Fixed.** A planned, ref or review-request note on a database that has not
  had migration 0013 is answered with a 500 instead of a 400: the operator,
  not the client, can fix it. The server log names `leep-server migrate`
  under the request's id. The CLI's `--json` error marks it retryable, as it
  does any 500, and a retry succeeds only once the database is migrated.

### `leep status` stays quick with the server down, on Windows too
- **Fixed.** After a request fails to connect, the client skips the server
  in its best-effort requests for 30 s, or until the server next answers.
  These are the notes on changed files, the notices, and the deleted files'
  contents `status` fetches to find renames. On Windows a connect to a
  closed port takes about 2 s, so an offline `leep status` took about 6 s
  for three such requests; it now pays for one.
- **Tests.** `best_effort_requests_skip_a_server_that_refused`: no
  best-effort request reaches a server that refused a moment ago, a request
  the command needs is still sent, and its answer ends the skip.

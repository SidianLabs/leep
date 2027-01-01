### Time limits for database sessions
- **Added.** Every Postgres connection asks for
  `idle_in_transaction_session_timeout` (30 s), keepalives from the
  database's end (10 s, 5 s, 3), `tcp_user_timeout` (30 s) and
  `client_connection_check_interval` (5 s). A setting the database or a
  pooler refuses is logged and skipped; the server still starts. Migrations,
  `backup` and `restore` turn the idle limit off for their own transactions
  (ADR 0160).
- **Added.** Postgres lease calls have a 5 s limit on the server's side and
  wait at most 2 s for a lease connection. A call past it counts in
  `leep_meta_lease_calls_cut_total`, and its connection is closed unless
  it answers a ping within 5 s.
- **Changed.** A session ended by the idle limit (SQLSTATE `25P03`) is
  answered 503 `unavailable`, like a lost connection.
- **Changed.** `forward_wait` is one deadline over a coordinated land's
  routing and forwarding. A land that never reached a forward is answered
  503 `unavailable` at it, not 409 `forward_failed`.

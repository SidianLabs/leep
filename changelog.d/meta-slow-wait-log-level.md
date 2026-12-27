### Slow waits for a Postgres connection
- **Changed.** A request that waited over 2 s for a connection of the main
  pool is logged at debug level, not as a warning. A server whose pool was
  full wrote one line for every request that waited so long.
  `RUST_LOG=info,sqlx::pool::acquire=debug` brings the lines back. The small
  pools for lands, the index warmer and leases still warn.

### verify labels, connection-cap warning and sizing for large fleets
- **Changed.** `leep-server verify` lists a kind's absent derived rows as
  `not indexed` instead of `missing`, with a one-line legend: they derive
  when a query needs them and are not damage. The JSON field stays
  `missing`.
- **Added.** When every `--max-connections` slot is in use, the server
  counts `leep_connections_at_cap_total` and logs a `WARN` at most once a
  minute. `docs/OPERATIONS.md` explains how to size the cap for 20,000-agent
  fleets: `--max-connections 25000` with a matching open file limit, or
  several servers behind a load balancer.
- **Fixed.** A test of on-disk store size no longer fails when a server's
  temporary file disappears while the test is measuring.

### A full server closes idle connections for new ones
- **Changed.** With every `--max-connections` slot in use, a new connection
  waited until another closed, up to `--header-read-timeout` (30 s) behind
  clients that had finished and kept their connection. Now one that has been
  idle for five seconds gives way: one that never sent a request first, then
  the longest idle. A caller refused with `Retry-After` keeps its connection
  until it was to be back, within `--header-read-timeout`. Counted in
  `leep_connections_gave_way_total`. Connections with a request in progress
  are never closed for it; one still sending a request head after five
  seconds is.

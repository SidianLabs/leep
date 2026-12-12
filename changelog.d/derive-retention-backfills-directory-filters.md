### Search retention's backfill derives missing directory filters
- **Added.** On a server that warms the search index (`--indexing local`,
  or `lease` with `search` among its `--index-kinds`; warming on;
  `--warm-search`), each search retention
  pass also checks that every current head's directory filters are stored
  and derives the missing ones as the warmer would
  (`leep_search_retention_rows_total{kind="tree-trigrams-v2",outcome="backfilled"}`):
  the safety net that lets later changes expire filters at rest. Every
  current root is asked about each pass, even with no ref moving, so
  filters removed by a `repair drop` that finished come back (a drop
  stopped part way can leave a root's filter over missing descendants,
  which the backfill, asking only roots, does not notice; run the drop
  again to the end); what the backfill remembers as checked is forgotten
  daily. The rows its filter derivations write
  count against the backfill's 4,096 rows a pass, a soft bound a pass may
  overshoot by one 1,024-row write batch; an unfinished backfill goes on
  at about 4,096 rows an interval (hourly by default).
- **Added.** `leep_search_retention_rows_total{outcome="failed"}` counts
  the rows and filters the backfill could not derive; the pass's log line
  carries `backfill_failed`.
- **Changed.** `repair drop` of a search kind also takes the search
  retention's lease, waiting `--index-fence` for a former holder (once any
  pass has run, the full fence on every such drop), and is refused (exit
  2) while a retention pass runs, however long, or another drop holds it;
  every write a retention pass makes stops once its lease is lost (ADR 0058
  amendment). The drop gives the lease back before it exits, refused or
  failed included. Run `repair drop` with a `leep-server` binary at least
  as new as the servers': an older one does not take the search
  retention's lease.
- **Fixed.** A blob the backfill cannot read no longer fails the whole
  pass before it deletes anything: the row is counted, reported in one
  warning a pass, and tried again by the next pass.

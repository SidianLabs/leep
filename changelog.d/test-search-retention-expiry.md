### The filter expiry e2e test no longer stalls when its lands come close
- **Tests.** `old_revisions_search_right_after_filters_expire` timed out
  now and then waiting for two expired directory filters. A derived
  segment pass walks what search retention keeps live again only when the
  ref log moves (or an hour later), so the first walk after the test's
  last land settled which heads count as live, and with lands close
  together inside the 1 s window fewer than two were dead until the ref
  log moved. The test now waits until every land has left the window and then moves a ref of its
  own, and on a timeout prints each server's pass, filter expiry, abort,
  retirement and error counters.

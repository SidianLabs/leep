### A summary log page holds summaries, not changesets
- **Changed.** `GET /v1/log/{id}?fields=summary` keeps each entry as a
  summary as soon as the walk takes it, so the changes of the changesets
  on the page are no longer held until it is encoded. This holds for the
  plain, filtered, path and follow logs. The entries and the cursors are
  the same as before, and a cursor of either shape still continues the
  other. A path log reads the changesets its walk did not read a batch at
  a time.

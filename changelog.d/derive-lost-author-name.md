### An index derivation cut short stores the author names it met
- **Fixed.** When a request that derived the `log` filter index timed out or
  was cancelled, the server could take the name of an author new to it for
  stored although it was not. `log` filtered by any author then read that
  author's changesets too: slower, with the right answer. The name was missing
  until a changeset of that author was derived after a restart. To store
  names an earlier version missed, run `leep-server repair rederive --kind
  log-filter-v1`.

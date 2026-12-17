### No `landed` notices for changes a merge already brought in
- **Fixed.** After `leep merge main`, a commit could print a `[landed]`
  notice for every older change to its files, some weeks old, though the
  merge had brought them in. The server now names only lands that the
  session's work does not hold.

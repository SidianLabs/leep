### `leep watch --once` says where to resume
- **Fixed.** `leep watch --once` without `--after` started at the tail and
  so always printed nothing, with no way to learn a cursor. It now says on
  stderr that there are no events yet and the `--after` cursor to pass
  next time; with `--after`, it ends by naming the next cursor.

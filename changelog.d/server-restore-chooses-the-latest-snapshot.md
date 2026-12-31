### Restore takes the latest snapshot and refuses a source without the blobs
- **Fixed.** `restore` and `backup-verify` without `--snapshot` take the
  snapshot whose manifest records the latest snapshot time, the name only
  breaking a tie. Before, they took the last name in sorted order, so a
  snapshot made with `--name pre-upgrade` stayed "newest" after every later
  dated one. They print which snapshot they chose and when it was taken. A
  sealed snapshot whose manifest cannot be read is named, and only an
  explicit `--snapshot` goes on. The list of backup runs shown for a root
  folder uses the same order.
- **Fixed.** `restore` refuses, before it loads the metadata, a blob source
  that is empty or does not exist when the backup copied blobs, also with
  `--no-check`. From the backup's pool, it also refuses when the pool lists
  fewer objects than it held when the snapshot was taken, unless
  `--accept-failed-check` is given.
- **Fixed.** `restore` finds out whether the destination metadata store is
  empty without migrating it, so a database of an older version that is
  refused for holding data is left exactly as it was.

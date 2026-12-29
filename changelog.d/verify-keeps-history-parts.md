### `verify --full` reads history parts again far less often
- **Changed.** `verify --full` kept 64 history parts and dropped them all
  when it had more, so on a store with many refs it read the same rows of
  the database again and again, one at a time. It now keeps up to 64 MiB of
  them, and takes the row it reads for a changeset's own check over one it
  kept. It checks the same things, and on a store that does not change
  while it runs it finds the same problems. Damage that appears during a run
  is noticed less often, because a part read once is used for longer; the
  next verify finds it.

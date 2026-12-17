### Backup commands name the runs under a backup root
- **Changed.** `leep-server backup-verify --from` and `restore --from`, given
  a folder that holds one backup directory per run (what
  `backup --out /backup/<stamp>` leaves night after night), still refuse it,
  but now list the runs found there, newest first by their newest sealed
  snapshot, and suggest `--from <path>/<newest>` instead of only saying
  `no <path>/snapshots`. They never pick a run on their own.

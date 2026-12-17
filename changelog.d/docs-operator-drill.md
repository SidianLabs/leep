### Deploy and operations docs corrected by following them
- **Docs.** The cron lines for backup, GC and repack failed as printed, because
  cron jobs do not have the server's settings. They now run as the server's user
  through a small `leep-env` wrapper, described in `docs/DEPLOY.md`.
- **Docs.** `docs/DEPLOY.md` has the backup and upgrade commands for an install
  from binaries, and its environment variable table is whole again.
- **Docs.** The unreachable-changeset GC job writes its metrics where
  node_exporter reads them.

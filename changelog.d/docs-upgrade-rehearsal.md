### Upgrade steps say what a rehearsal found
- **Docs.** OPERATIONS.md, "Upgrading", now has a paragraph on migrations
  12 and 13: both may run beside v11 servers, but after 13 an old server
  that stops cannot start again, and the way back is the backup. Step 2
  says where a build of `main` keeps its notes (`changelog.d/`), and step 4
  how long one server is down and to stop an old server only to start its
  replacement. Step 6 says that a squash stored before the update stays
  without a row, so a branch stacked on it is copied onto a new ref.
  `upgrade-index --yes` waits 60 s when it takes a warmer's lease, and a
  rerun after a killed run waits about 20 s for that run's lease. A
  restore killed in its closure check is checked with `verify`, or redone
  with `--force`, not `--resume`. `migrate --status` prints the write
  guards only once the schema is current. DEPLOY.md says a killed
  `index-reviews` leaves the guard set without the marker.

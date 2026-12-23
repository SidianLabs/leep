### Upgrade steps say what a rehearsal found
- **Docs.** OPERATIONS.md, "Upgrading", now has a paragraph on
  migrations 12 and 13: both may run beside v11 servers, but after
  either one an old server that stops cannot start again, and the way
  back is the backup. Step 2 says where a build of `main` keeps its
  notes (`changelog.d/`), and step 4 how long one server is down and to
  stop an old server only to start its replacement. Step 6 says that a
  squash stored before the update stays without a row, so a branch
  stacked on it is copied onto a new ref. `upgrade-index --yes` waits
  its 60 s fence whenever the lease it takes had a holder before, a
  killed run included; a rerun that asks for the lease within 6 s of a
  killed run's last renewal is refused, and run again it waits the
  fence. A restore killed in its closure check is checked with `verify`,
  or redone with `--force`, not `--resume`. `migrate --status` prints
  the write guards only once the schema is current. DEPLOY.md says a
  killed `index-reviews` leaves the guard set without the marker.

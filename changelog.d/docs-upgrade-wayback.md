### Updating by a full stop, and what a restore gives back
- **Docs.** `docs/DEPLOY.md`: an install from binaries updates by a full
  stop: every writer stopped, a backup and its check with the old binary,
  `migrate` and a check of the store with the new one on a loopback port,
  then the start, with index commands after it; the binaries built on
  another machine and compared by `sha256sum`; how to be sure the check
  server has ended; and the way back in each case, with the undos it needs
  first and what it keeps and loses. `index-reviews` locks out servers
  without the review index, not every older one.
- **Docs.** `docs/OPERATIONS.md`: the full stop in "Upgrading"; what clients
  see while no server answers, behind a gateway too, and when a land run
  again afterwards lands once; after a restore, a git mirror starts with a
  new, empty work dir, and what it brings back from git and what is lost for
  good; a working copy based after the snapshot needs a new `leep init`.

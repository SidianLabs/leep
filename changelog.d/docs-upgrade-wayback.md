### What a restore gives back, and pausing writes for an update
- **Docs.** `docs/OPERATIONS.md`: after a restore, a git mirror starts with
  a new, empty work dir, and what it brings back from git and what is lost
  for good (changeset ids, notes and reviews of those changesets, the ref
  log, working copies based on them); requests made while no server listens
  in an update fail with exit 3 and are run again; how to pause writes with
  token roles, its limits, and that the owner decides on it.

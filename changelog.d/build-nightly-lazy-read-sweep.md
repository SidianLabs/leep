### The lazy-read sweep runs every night
- **Tests.** A scheduled workflow runs `scripts/lazy-read-sweep.sh` once a
  night (and by hand), never on a push and not as a required check, so a
  new read of a lazily created tree outside its changesets' scope shows
  within a day. A failed night keeps the site list and the logs as an
  artifact.

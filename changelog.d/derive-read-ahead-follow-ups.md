### Read-ahead follow-ups
- **Changed.** Walks of parents (merge bases, ancestry, the land window,
  changeset GC's scan) no longer read ahead changesets whose parents and
  generation they already keep, such as one let go and guessed again; what
  lies below such a changeset is still guessed.
- **Fixed.** A changeset read ahead before its generation had a row is
  ordered once the walk finds the generation, so it is let go like the
  rest instead of staying held. The read-ahead's marks of changesets let
  go are pruned once the walk has taken them, passed them or has what it
  needs of them. A walk that only goes down drops guesses it has passed
  instead of following their parents, and one call follows only so many
  guesses the walk already has, so a long warm stretch is not walked in one
  step. A cut read's send budget is scaled before it is divided, so only a
  budget below the ratio itself gives nothing, not every one below sixteen
  times it.
- **Docs.** ARCHITECTURE names a known cost: many wide old branch tips,
  each merged with a few small changesets above, are read a second time
  halfway down and fill the read-ahead's limit near the last merges, so
  most of the walk's reads then answer one changeset until it reaches
  them.

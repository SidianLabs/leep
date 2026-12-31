### Read-ahead follow-ups
- **Changed.** Walks of parents (merge bases, ancestry, the land window,
  changeset GC's scan) no longer read ahead changesets whose parents and
  generation they already keep, such as one let go and guessed again; what
  lies below such a changeset is still guessed.
- **Fixed.** A changeset read ahead before its generation had a row is
  ordered once the walk finds the generation, so it is let go like the
  rest instead of staying held. The read-ahead's marks of changesets let
  go are pruned once the walk has taken them. A cut read's send budget is
  scaled before it is divided, so a small budget is not cut to nothing.
- **Docs.** ARCHITECTURE names a known cost: many wide old branch tips,
  each merged with a few small changesets above, are read a second time
  halfway down and fill the read-ahead's limit near the last merges, so the
  walk reads in smaller batches until it reaches them.

### The mirror keeps a fast-forward to another ref's export, and peels annotated tags
- **Fixed.** Any commit the mirror had exported counted as "Leep moved
  back" when a remote branch was ahead at it. A person who fast-forwarded
  a branch to a commit exported for another ref (a review ref, say) left
  the ref `rewound` until an operator acted, and on a ref in
  `--allow-rewind` the mirror pushed the old tip back over their push.
  Now only a tip this ref held counts: the one the mirror last pushed for
  it, or one whose changeset the ref log shows it held (ADR 0046 is
  amended). Another ref's export is a fast-forward: with `--import` the
  Leep ref moves to its changeset, and otherwise the ref is
  `remote-ahead`. A git-primary ref takes it back as before. With
  `--on-divergence merge`, a diverged branch someone pushed another ref's
  commit to is now merged, where it was only reported; a diverged tip the
  ref held is still reported and not merged.
- **Fixed.** An annotated tag on the remote counted as the tag object,
  not the commit it names, so a tag someone made with `git tag -a` on the
  commit Leep exports the tag to showed as diverged. The mirror now reads
  the commit, and such a tag is in sync.

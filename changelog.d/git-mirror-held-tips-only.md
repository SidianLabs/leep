### The mirror takes a fast-forward to another ref's export as a fast-forward
- **Fixed.** Any commit the mirror had exported counted as "Leep moved
  back" when a remote branch was ahead at it. A person who fast-forwarded
  a branch to a commit exported for another ref (a review ref, say) left
  the ref `rewound` until an operator acted, and on a ref in
  `--allow-rewind` the mirror pushed the old tip back over their push.
  Now only a tip this ref held counts: the one the mirror last pushed for
  it, or one whose changeset the ref log shows it held (ADR 0046 is
  amended). Another ref's export is a fast-forward: with `--import` the
  Leep ref moves to its changeset, and otherwise the ref is
  `remote-ahead`. A git-primary ref takes it back as before.

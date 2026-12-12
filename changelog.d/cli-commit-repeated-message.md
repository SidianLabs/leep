### Repeated `-m` makes paragraphs
- **Fixed.** `leep commit -m SUBJECT -m BODY` no longer fails with "the
  argument '--message <MESSAGE>' cannot be used multiple times" (exit 2).
  As in git, each `-m` becomes a paragraph, separated by a blank line.
  `amend`, `merge`, `stash`, `review approve`, `review reject`,
  `review withdraw` and `review request` take repeated `-m` the same way.

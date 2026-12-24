### A copy whose original was swept lands again
- **Fixed.** Landing a server copy whose original the changeset sweep had
  deleted answered 404 for that original, so the change could not land.
  Now such a copy replays, and one that changes nothing is left out when
  the ref already holds another copy of the same original. A missing
  original never counts as reviewed or signed: a ref that needs a review
  still refuses the copy until it has its own.

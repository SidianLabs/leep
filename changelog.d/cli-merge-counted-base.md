### Merges on a counted base
- **Fixed.** `leep merge` with a conflict on a server that counts
  squashes (ADR 0129) failed with "upgrade the server" when the other
  side had a file the merge rightly left out, such as one the lower ref
  added and this branch deleted. The check for an older server now
  compares from the base the server merged against. An older server that
  leaves out the clean files is still refused.
- **Fixed.** `leep merge` on such a server skipped the client's own look
  for an equal tree. A ref built on a lower ref that was restacked and
  then squashed onto the target merged against the first squash only,
  and brought back in silence what it had undone of the lower ref. The
  look now runs there too and stops with `leep restack` as the way out;
  when it cannot finish it warns and goes on, as before.

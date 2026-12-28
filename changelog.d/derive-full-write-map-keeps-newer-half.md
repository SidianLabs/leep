### A ref that writes many paths keeps the land fast path
- **Fixed.** The leader remembers which paths recent changesets wrote, up to
  2^20 paths and directories, so that a land touching none of them needs no
  merge. Once full it started again from the head, and every land based on
  an older head was merged in full. It now forgets the oldest changesets
  until it is half empty and still answers for the newer ones.

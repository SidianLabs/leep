### Creates keep their parent's ids, not the parent
- **Changed.** A create reads its parent changeset to learn that it is
  stored and what its own parents are, and kept all of it until the new
  changeset was written. A changeset names every file it changed, so a burst
  of creates on one that changed many held as many copies of that list. Only
  the ids are kept now. In one benchmark, 3,000 agents creating and landing at
  once on a parent that had changed 6,200 files, the server's own memory
  peaked at 265 to 285 MB, against 704 to 912 MB before (three runs each).
  The saving grows with the number of files the parent changed, not with the
  size of the repository.

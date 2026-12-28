### A commit goes through when the cache's disk is full
- **Fixed.** A commit no longer fails when the cache cannot keep a copy of
  a new file because the disk is full: the file goes from the working copy
  and a warning counts the files the cache keeps no copy of. A full disk
  while leep writes its own files in `.leep` now names the file and says to
  free room and run the same command again, not the download advice about
  room for each file twice. When that happens after the server made the
  changeset of a commit, amend, merge or pick, the error names it and says
  it stays on the server on no ref, harmless.

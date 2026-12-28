### A commit goes through when the cache's disk is full
- **Fixed.** A commit no longer fails when the cache cannot keep a copy of
  a new file because the disk is full: the file goes from the working copy
  and a warning says how many did. A full disk while leep writes its own
  files in `.leep` now names the file and says to free room and run the
  same command again, not the download advice about room for each file
  twice.

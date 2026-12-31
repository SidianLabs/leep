### Deletes of packed objects read only new tombstone lines
- **Faster.** Each delete of a packed object on a filesystem store re-read
  the whole tombstone file (issue 162), and each scan copied every pack's
  set of deleted hashes. On Unix a scan now reads only the lines added
  since the last read, while the file is the one read before; a smaller or
  replaced file, a pack the last read did not list, or any doubt, means a
  whole read, as it always does on Windows.
  Views share the sets of deleted hashes instead of copying them.

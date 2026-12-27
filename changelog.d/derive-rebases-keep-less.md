### A rebase no longer holds the original's list of files
- **Changed.** A rebase kept the decoded original while it merged and while
  it wrote the copy, though it needs only the parent, author, message,
  timestamp and metadata. In one measurement, a test with 20 rebases of 5,000
  files each, those waiting in the merge held 8.8 MB before and 0.2 MB now;
  while it writes the copy each still holds the copy's own list. A rebase of
  a few files saves about 1 KB.

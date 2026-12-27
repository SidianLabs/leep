### Single-file reads are tried again and name the file
- **Fixed.** `restore` (of a path, or `--source`), `resolve --ours` and
  `--theirs`, and the put-back of `merge`, `cherry-pick`, `revert` and
  `restack --abort` read a file's content with one try: a server that
  failed once, or was away for a moment, stopped them. They now download
  it as a checkout does, with the same tries, the same wait through an
  outage, and the same error, which names the file. Nothing in the working
  copy changes when the file cannot be read, as before, and the exit codes
  are unchanged.

### `leep files` lists the tracked files
- **Added.** `leep files [PATH...]` prints every file a commit in this
  working copy would record, from `.leep` and the disk alone, so it works
  offline; `--rev REV` lists a revision's files from the server, and
  `--json` adds each file's kind and size.

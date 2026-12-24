### `leep files` lists the tracked files
- **Added.** `leep files [PATH...]` prints every file a commit in this
  working copy would record, from `.leep` and the disk alone, so the
  listing needs no server (a check for notices may still be sent, as for
  any command); `--rev REV` lists a revision's files from the server, and
  `--json` adds each file's kind and size, with the exact names.

### leep init --keep-files keeps the edits of a lost working copy

- **Added.** `leep init --keep-files [--at REV]` makes a working copy over
  the files already in a folder and writes none of them, so the edits of
  a copy whose `.leep` was lost or damaged show as changes. The base comes
  from `--at`, the old state.json (a whole id only) or the session, and
  must be on the server and in the ref's history; when sources differ or
  none can be trusted it refuses, and it never takes the ref's head. The
  old `.leep` is kept inside the new one and put back on failure; missing
  files are kept as deleted, files with conflict markers are named, and
  unfinished work in the old state is reported as not carried over.

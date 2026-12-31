### leep init --keep-files keeps the edits of a lost working copy

- **Added.** `leep init --keep-files [--at ID]` makes a working copy over
  the files already in a folder and writes none of them, so the edits of
  a copy whose `.leep` was lost or damaged show as changes. The base comes
  from `--at` (an id, never a ref name), the old state.json (a whole id
  only) or the session, must be on the server and in the ref's history,
  and the answer says where it came from; when sources differ, none can be
  trusted, or state.json names a commit not landed yet, it refuses and
  names what works. The old records stay inside `.leep`; the private
  mark, the agent's file and the workspace links stay in place; a run cut
  off part-way or killed is finished by the next one, and a failure puts
  the old records back. The old ref is kept without `--ref`, and the
  old server is only offered. Missing files are kept as deleted, files
  with conflict markers are named, and what is not carried over is said.
  The damaged-copy hint names it as the shorter way when a base is known.

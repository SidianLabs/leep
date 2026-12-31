### leep-mcp refuses a land without base that would undo a newer change
- **Fixed.** Without `base`, `leep_commit_and_land` built on the head of
  the target ref, so a file read before another agent changed it replaced
  the newer file and silently undid that change. leep-mcp now remembers the
  version of each file it served (`leep_read_file`) or sent, and refuses
  such a land, with `force` too, naming each file, the revision it was read
  at and the head, and saying how to go on: read it again, or give that
  revision as `base` so that the server merges.
- **Added.** A land without `base` that replaced or deleted a file this
  process had not read lists it in `replaced_unread`.

### leep-mcp refuses a land without base that would undo a newer change
- **Fixed.** Without `base`, `leep_commit_and_land` built on the head of
  the target ref, so a file read before another agent changed it replaced
  the newer file and silently undid that change. leep-mcp now remembers the
  last versions of each file it served with `leep_read_file` (or showed
  whole in a conflict report) or landed, and refuses such a land, with
  `force` too, when a file is newer at the head than the client's copy, or
  was put back to an older version since. The refusal names each file, the
  revision it was read at and the head, and says how to go on: read it
  again, or give that revision as `base` so that the server merges. A
  repeat after a lost answer is checked too, and its refusal says the first
  call may have landed. `leep_resolve_and_land` checks the files it is
  given that are not conflicts the same way, at the report's `onto`.
- **Changed.** Files seen only through `leep_diff`, `leep_context` or search
  results, or in another process, are not known to leep-mcp: read them with
  `leep_read_file` before a land without `base`, or give `base`.
- **Added.** A land without `base` that replaced or deleted a file this
  process had not read lists it in `replaced_unread`.

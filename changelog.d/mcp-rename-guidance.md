### A conflict over a moved file says where to start, as data
- **Fixed.** Where a conflict has `renamed`, the guidance of
  `leep_commit_and_land` and `leep_resolve_and_land` said to read
  `renamed.to` with `leep_read_file`, with no revision, so the agent read
  it at the target ref's head. When the agent's own change made the move,
  that file is not there. Each such conflict now carries `start_from`
  (the file to begin with, `path` at `rev`) and `add_edit_of` (whose edit
  to put into it: `side`, and that side's `path` at `rev`), chosen by the
  side that moved the file, and `to_conflicted` when `renamed.to` is a
  conflict of its own. The guidance states each rule once, names no path,
  and says "looks moved" where the match is not exact or has other
  candidates.

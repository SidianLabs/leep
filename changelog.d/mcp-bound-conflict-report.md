### Bounded conflict reports in leep-mcp
- **Changed.** A conflict report of `leep_commit_and_land`,
  `leep_resolve_and_land` and `leep_merge` returns at most 512 KiB of file
  text. A conflict whose text does not fit is named with
  `text_left_out: true` and its sides' sizes, and `read_sides` gives the
  revisions `leep_read_file` reads each side at. At most 1,000 conflicting
  paths are named, the first in path order, with `conflict_count` and
  `conflicts_not_named`. The refusal of `leep_resolve_and_land` names, in
  path order and up to the same limit, the paths that still have no
  resolution, with their sizes, so a report that named only some is
  finished a page at a time. `leep_commit_and_land`'s report lists at most
  200 `clean_paths`, with `clean_count`, as `leep_merge`'s did. The hidden
  character notice says when text was left out. Reports within the limits
  are unchanged; with 500 conflicting files of 8 KiB a report's text is
  618 KB instead of 22 MB.

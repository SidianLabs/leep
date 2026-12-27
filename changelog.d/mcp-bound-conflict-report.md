### Bounded conflict reports in leep-mcp
- **Changed.** A conflict report of `leep_commit_and_land`,
  `leep_resolve_and_land` and `leep_merge` gives the conflicts' text up to
  128 KiB, counted as sent (escaped). The first conflict always has its
  text. A conflict whose text does not fit after it is named with
  `text_left_out: true` and its sides' sizes, and `read_sides` gives the
  revisions `leep_read_file` reads each side at (a moved file's new file
  at `start_from`). At most 1,000 conflicting paths are named, the first
  in path order, with `conflict_count` and `conflicts_not_named`. The
  refusal of `leep_resolve_and_land` names, in path order and up to the
  same limit, the paths that still have no resolution, with their sizes or
  where a side moved the file, so a report that named only some is
  finished a page at a time. `leep_commit_and_land`'s report lists the
  first 200 `clean_paths`, with `clean_count` and a sentence in the
  guidance when there are more, as `leep_merge`'s did. The hidden
  character notice says when text was left out. Reports with at most 200
  clean paths whose conflicts all fit are unchanged; with 500 conflicting
  files of 8 KiB a report's text is 236 KB instead of 22 MB.

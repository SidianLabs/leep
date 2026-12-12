### Directory-scope overlaps rank below same-file overlaps
- **Changed.** A new overlap level, `in_scope`, between `near` and
  `same_file`: one session's path only lies in a directory the other
  scoped (one session scoped to all of `changelog.d` and your fragment in
  it). Such overlaps were `same_file` (or `claimed`, for a claim of a file
  inside someone's scoped directory), so one broad scope made every
  session in it overlap it and real same-file overlaps drowned in `leep
  who --overlaps` and in every command's notices. They are no longer said
  by default (`LEEP_NOTICE_LEVEL=in_scope` or `near` shows them), are
  listed below every `same_file` by `leep who --overlaps`, and never stop
  an MCP land. Equal paths stay `same_file`, a claimed directory keeps its
  level, and a crowded directory is still one line with a count
  (ADR 0096 amendment).

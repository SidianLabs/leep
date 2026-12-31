### Blame, file reads and line history take the path forms the other reads take
- **Fixed.** `GET /v1/blame`, `GET /v1/file` and the line log
  (`GET /v1/log/{id}/lines`) drop empty and `.` components from the path
  as `last-change` and the other path reads do, so `./src/x.rs`,
  `src//x.rs` and `src/./x.rs` answer as `src/x.rs` in `leep blame`,
  `leep cat`, `leep log -L` and the MCP tools `leep_blame` and
  `leep_read_file`. Before, they answered 400. A path that names the root
  or holds `..` is still refused.
- **Changed.** `leep blame` and `leep cat` from a subdirectory, given a
  path that is not at the root but names a file from the current
  directory (`a.txt` or `./a.txt`), say in the hint of their 404 that the
  path is from the repository's root and name the path to give, as
  `leep last-change` does.

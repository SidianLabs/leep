### Blame takes the path forms the other path reads take
- **Fixed.** `GET /v1/blame`, `leep blame` and the MCP tool `leep_blame`
  drop empty and `.` components from the path as `last-change` and the
  other path reads do, so `./src/x.rs`, `src//x.rs` and `src/./x.rs`
  blame `src/x.rs`. Before, they answered 400. A path that names the root
  or holds `..` is still refused.
- **Changed.** `leep blame` and `leep cat` from a subdirectory, given a
  path that is not at the root but names a file from the current
  directory, say in the hint of their 404 that the path is from the
  repository's root and name the path to give, as `leep last-change` does.

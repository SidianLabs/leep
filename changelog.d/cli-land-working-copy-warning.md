### A land is reported as landed even if the working copy cannot follow
- **Fixed.** When the server rebased a land and the working copy then could
  not be moved to the landed copy, `leep land` says that it landed, warns
  how to move the working copy and exits 0. `--json` prints one document,
  with the reason in `working_copy_error`.

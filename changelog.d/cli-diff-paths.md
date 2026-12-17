### `leep diff PATH` works without `--`
- **Changed.** `leep diff src/main.rs` shows the changes to that path instead
  of failing with `revision not found`. A name that is both a revision and a
  path is still the revision, and a note says so.
- **Fixed.** `leep diff -- PATH` says so when the working copy has no such
  path, instead of printing nothing. Paths are relative to the current
  directory, which is easy to miss from a subdirectory.

### Paths with empty or `.` components name what they say
- **Fixed.** The `path` of `tree`, `log`, `provenance`, `last-change` and
  `review-refs`, and the `prefix` of `files` and `diff`, drop empty and `.`
  components as search's `path` does, so `./src`, `src//lib` and
  `src/./lib` answer as `src` and `src/lib`, and `.` as the root. Before,
  a file list, diff, log or provenance with `./src` or `src/./lib` answered
  nothing, the tree listing 404, and a file list or diff with `src//lib`
  400 on the first file below it; `last-change`, `review-refs` and a
  followed log answered 400. A path that needs no cleaning keeps the page
  cursors it had. A log with `path=.` is limited as one without a path.

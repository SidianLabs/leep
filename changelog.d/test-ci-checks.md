### Check summaries cannot forge lines in `leep checks`
- **Fixed.** `leep checks status` printed a check's summary and URL as
  posted, so a summary holding a newline or terminal escape (test output
  pasted by a CI job) could print a line of its own, such as a fake
  `known good on main`, or drive the terminal. Summaries, URLs and the
  suspects' titles, authors and agent models in `leep checks culprits` are
  now printed on one line with control and bidirectional characters escaped
  (`\n`, `\u{1b}`); plain text prints as before. `--json` is unchanged.

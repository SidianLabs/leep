### Many waiting paths are listed ten at a time

- **Changed.** A land refused for review, `leep review status` and the
  lines after an approve or reject list ten waiting paths when more wait,
  rejected ones and ones no owner can approve now first, then how many
  more there are, of each kind, and the command that lists them: the
  first land of a whole tree printed one line per file.
  `leep review status --all` and `--json` list every path.
- **Fixed.** `leep who` and the notices a command shows read a path as
  the server reads a declared one, so `src//a`, `./src/a/` and `/src/./a`
  name `src/a`: `leep who src//a` no longer leaves out the notices about
  `src/a`, and the review refs it lists are headed with `src/a`.

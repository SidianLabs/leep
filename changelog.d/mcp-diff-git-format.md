### The MCP `leep_diff` tool prints what `leep diff` prints
- **Changed.** `leep_diff` prints the blocks of `leep diff FROM TO` through
  the same writer (ADR 0142): `diff --git` headers with git's mode,
  rename and `index` lines, a symbolic link change as a delete and an
  add, `\ No newline at end of file`, quoted paths, and `Binary files ...
  differ` with `/dev/null` for a missing side. Its `diff --leep` headers
  are gone. An exact rename or a change of mode only downloads nothing.
- **Fixed.** `leep_diff` kept its 256 KiB limit only between files, so one
  large file could take an answer past 2 MiB; a block is now cut at a
  line. One call reads at most 16 MiB of content, judged from the listed
  sizes before any download, where a thousand changed files of 1 MiB were
  read whole for a small answer. A file left out or cut is named on a line
  starting `[leep_diff:`, and a first such line says the patch is not
  complete and must not be applied as it is.

### Files whose name is not UTF-8 are named, not passed over
- **Fixed.** `status`, `diff` and `commit` name each file they leave out
  because its name is not UTF-8 (escaped, the first five, then a count) on
  stderr and in `not_utf8` with `--json`, instead of leaving it out in
  silence; `status` no longer calls such a working copy clean.
- **Fixed.** A checkout where a folder stands where the target has a file
  removes the folder when the tracked files it removes leave it empty, and
  writes the file; it used to refuse with "untracked file would be
  overwritten", and `--force` stopped part way with "Is a directory". A
  folder holding anything else is refused before anything is written,
  `--force` too, naming what is in it, checked again after the downloads.
- **Fixed.** `workspace remove` keeps two names that are not UTF-8 apart
  and names them escaped, and no longer fails on a folder with such a name.
- **Fixed.** `apply`'s summary and the lines `restore`, `reset`, `resolve`
  and `commit`'s marker warning print now escape the paths they name.

### `leep restore` looks at what stands in the way first
- **Fixed.** `leep restore` where a folder stood at a file's path, or a
  file where a folder was needed, stopped with a raw "Is a directory" or
  "File exists" error that named no path, and the files after it were
  not restored, while those before it were. It now looks before its first
  write: a folder or file that holds only what the restore removes anyway
  (tracked, unchanged files for `--source`; with `--force`, the new files
  the paths cover) is removed first, and anything else, such as an
  ignored file, stops it, naming the path; nothing is written or removed.
  `leep stash` checks the same way. A link where a folder is needed is
  never followed, and is now refused before the first write too, unless
  `--force` names it, when the link itself is removed.

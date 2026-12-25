### `leep restore` looks at what stands in the way first
- **Fixed.** `leep restore` where a folder stood at a file's path, or a
  file where a folder was needed, stopped with a raw "Is a directory" or
  "File exists" error that named no path, and the files after it were
  not restored, while those before it were. It now looks before its first
  write: a folder or file that holds only tracked, unchanged files the
  restore removes anyway (`--source` with a file where the working copy
  has a folder) is removed first, and anything else stops it, even with
  `--force`, naming the path; nothing is written. A link where a folder
  is needed is never followed, and is now refused before the first write
  too.

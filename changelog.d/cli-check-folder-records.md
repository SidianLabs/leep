### A working copy's records are checked when they are read
- **Fixed.** leep checks what a working copy's `.leep` holds each time it
  opens it, before writing anything. Every recorded path and sparse prefix
  must name a place inside the working copy. `.leep`, its `tmp` folder and
  the files leep keeps there must not be links. A record that fails is
  refused with one line naming the file and the field. An agent token file
  must be a small regular file. A path with a link among its folders is
  not read through.
- **Fixed.** A checkout from a version where a folder is a tracked
  symbolic link to one where that folder holds files no longer stops
  before it writes.
- **Changed.** Repository paths that use any of the short names Windows
  gives `.leep` or `.git` (`LEEP~2`, for example) are refused, as `LEEP~1`
  already was. A working copy that tracks a file with such a name is now
  refused. Rename the file with an earlier leep, then clone again.

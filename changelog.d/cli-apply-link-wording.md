### `leep apply` names a symbolic link in the way as one
- **Fixed.** A path the patch writes under a symbolic link is refused, as
  before, with "is a symbolic link, not a directory" instead of "is a file".

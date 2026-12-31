### Blame goes on past an older version that is not UTF-8
- **Fixed.** A file whose history holds a version that is not UTF-8 (binary,
  Latin-1) on its first-parent line no longer fails to blame with 400 "not
  valid UTF-8": as with a rename source or merge side that is not UTF-8,
  that version is not followed, and the first good version after it owns
  its lines, which is where `log -L` already ends the same lines. A top
  version that is not UTF-8 still answers 400.

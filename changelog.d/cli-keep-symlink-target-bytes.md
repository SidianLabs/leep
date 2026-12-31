### Link targets that are not UTF-8 are kept
- **Fixed.** On Unix, `leep` read and wrote a symlink's target as text, so
  bytes that are not UTF-8 became U+FFFD. A commit stored the changed
  target, a checkout wrote a link that pointed elsewhere, and two such
  targets read as the same. The target's bytes are now kept as they are,
  as git and the git bridge keep them. A link with such a target that was
  committed before shows as modified once; committing it stores its real
  target. Windows is unchanged.

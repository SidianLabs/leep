### A strict land that leaves a member out is checked on a cold handle
- **Tests.** A strict land whose stack holds a pick of a change `main`
  reverted judges the stack whole without that member (`whole_without`).
  It now runs on a handle that refuses unscoped reads and empties its
  caches before every tree read, so each member's unstored tree is
  derived from the land's read scope (ADR 0069 section 5).

### A proposal for merging after a stacked branch lands as a squash
- **Docs.** ADR 0129 (Proposed): the server records which review tip a squash
  holds, and merges use it as the merge base, so a branch stacked on that tip
  merges the trunk without false conflicts.

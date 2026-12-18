### A proposal for merging after a stacked branch lands as a squash
- **Docs.** ADR 0129 (Proposed, not built) would have the server record which
  review tip a squash holds. Merges would then use that tip as the merge base,
  so a branch stacked on it could merge the trunk without false conflicts.

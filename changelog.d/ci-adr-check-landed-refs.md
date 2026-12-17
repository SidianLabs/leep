### The ADR number check ignores refs that have landed
- **Fixed.** `scripts/check-adr-numbers.sh --refs main` failed on a clean
  `main` when an old review ref held an ADR that was renumbered as it
  landed. It now skips refs that `main` contains and, after a squash, ADRs
  this tree has under another number with the same text. An unlanded ref
  that reuses a number still fails.

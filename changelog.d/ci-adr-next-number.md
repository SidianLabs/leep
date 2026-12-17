### The ADR number script can print just the next number
- **Added.** `scripts/check-adr-numbers.sh --next` prints the next free ADR
  number and nothing else, even when other refs clash.
- **Fixed.** Both it and `--refs` count ADRs that landed on `main` since the
  working copy was last synced. They could suggest a number already taken.

# Architecture decision records

One file per decision: `NNNN-title.md`, numbered in order and never
renumbered once on `main`. Take the number
`scripts/check-adr-numbers.sh --next` prints, and run
`scripts/check-adr-numbers.sh --refs main` before each land: it fails when another review ref adds an ADR with the
same number, which no path conflict shows. Whichever lands second
renumbers (and fixes its links). CI runs it on the tree alone. To reverse a decision, write a new ADR that supersedes it, and
update the old one's status line.

Records from before the trunk was renamed call it `leep-main`; it is the Leep
ref `main`.

Template:

```
# NNNN. Title
Status: Accepted | Superseded by NNNN
Date: YYYY-MM-DD

## Context
## Decision
## Consequences
```

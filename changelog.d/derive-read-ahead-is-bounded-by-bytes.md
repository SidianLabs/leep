### A derivation reads fewer wide changesets ahead
- **Changed.** A derivation of a range of changesets (first reads, the
  warmer, `repair rederive`) reads ahead of its work by what the decoded
  changesets take as well as by windows of 256: about 5.5 MiB a window
  ahead. Changesets of up to about 100 files read ahead as far as before;
  wider ones fewer, and never less than one window. The rows are the same.
- **Docs.** OPERATIONS.md says, beside `repair rederive`, that a
  `root_tree` rederive without `--missing` stores the whole tree of every
  changeset in its range, including trees `--lazy-create-trees` left out,
  and that `--missing` does not restore a lost tree whose row is there.
- **Tests.** The bound covers ordinary widths and holds wide ones back; a
  run with no room reads at most two windows past the oldest unfinished
  changeset; rows are the same, byte for byte, at 1, 4 and 8 jobs.

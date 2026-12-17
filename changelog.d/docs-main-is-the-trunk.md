### The docs name `main` as the trunk
- **Docs.** CLAUDE.md, CONTRIBUTING.md, docs/OPERATIONS.md, the
  `commit-and-pr` skill and `scripts/check-adr-numbers.sh` now call Leep's
  own trunk `main`. They said `leep-main`, a ref the server does not have,
  so their commands failed. Earlier entries and ADRs keep the old name.
- **Docs.** CONTRIBUTING.md asks for agent credit on commits, as CLAUDE.md
  does, and no longer says pull requests are merged on GitHub. The README
  gives the version as 0.0.1.

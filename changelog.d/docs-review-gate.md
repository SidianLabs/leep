### Every change is reviewed before it lands on main
- **Docs.** Work stays on its review ref until the coordinator says "land it":
  the worker reports the tip and what it ran, a reviewer agent reads the
  diff, and findings are fixed on the ref. This replaces agents landing their
  finished work without a review. `docs/PRODUCT.md`, `docs/OPERATIONS.md`,
  `CLAUDE.md` and the `commit-and-pr` skill say so.

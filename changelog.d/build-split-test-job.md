### CI's test job runs in parallel parts
- **Tests.** What the `test` job ran in one runner after another now runs as
  three jobs side by side: `test (lint)` (fmt, the scripts, clippy and the
  bench build), `test (unit)` (`cargo test` without leep-e2e) and
  `test (e2e)` (the workspace build and every leep-e2e target but crash).
  `test` passes only when all three passed, and fails when one failed, was
  cancelled or was skipped. The end-to-end part also fails on a `SKIPPED:`
  line. The three parts save their caches from `main` only.

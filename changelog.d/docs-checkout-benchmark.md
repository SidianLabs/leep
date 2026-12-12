### Checkouts download 32 files at a time
- **Changed.** A checkout now fetches up to 32 missing files at once
  (was 16; `LEEP_DOWNLOAD_JOBS` still overrides). From a sandbox about
  0.3 s from the server, a cold checkout of 869 files takes 10 s instead
  of 18 s.
- **Docs.** `docs/PERFORMANCE.md` has the measurements behind the default,
  "Checkout from a remote sandbox", and `docs/CLI.md` says where the
  blob cache lives by default.

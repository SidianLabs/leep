### Checkouts download files in parallel
- **Changed.** A checkout fetches the files it is missing up to 16 at a
  time (`LEEP_DOWNLOAD_JOBS`, at most 256) before it writes any, so a
  checkout over a slow link takes seconds instead of minutes. A failed
  download still fails the checkout with nothing on disk changed.

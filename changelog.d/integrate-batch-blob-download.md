### Checkout progress covers downloads
- **Changed.** A big checkout on a terminal now shows `downloading N/M
  files` while blobs arrive, counting both batched downloads and the
  per-file fallback (an older server, or what a batch left out), before
  the `checking out N/M files` line. Before, nothing was shown until every
  download had finished, which on a cold checkout is most of the wait.

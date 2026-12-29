### How many agents a small server carries
- **Docs.** `docs/OPERATIONS.md` (Memory per process) says how many agents
  landing at once servers of 512 MB to 4 GB carried and at which numbers they
  were killed, with and without a history, and what to set where a larger
  crowd can come. For servers with little memory it now advises a
  `--derive-cache-bytes` of 128 MiB with 1 GB and 256 MiB with 2 GB instead of
  64 MiB, with which the log of a busy file took over a second each time.

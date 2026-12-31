### End-to-end tests start one process at a time
- **Tests.** On macOS the standard library marks a new pipe close-on-exec
  only after making it, so a process another thread starts in between
  inherits the pipe, and a command reading it waits until that other
  process ends. The coordination demo hung this way. Every process start
  in the end-to-end tests, also between parallel tests of one file, now
  goes through one lock, held for the start only, and a harness test fails
  on a start that bypasses it. When a command in the demo does not end,
  the watchdog's report says whether its process is still running, has
  exited with its output still held open, or is gone.

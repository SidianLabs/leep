### End-to-end tests start one process at a time
- **Tests.** On macOS the standard library marks a new pipe close-on-exec
  only after making it, so a process another thread starts in between
  inherits the pipe, and a command reading it waits until that other
  process ends. The coordination demo hung this way. The end-to-end tests
  that start processes from several threads (the demo, the crash tests
  and the mirror tests, and the shared helpers) now start each process
  under one lock, held for the start only. When a command in the demo
  does not end, the watchdog's report says whether its process is still
  running, has exited with its output still held open, or is gone.

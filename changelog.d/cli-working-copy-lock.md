### Commands in one working copy take turns
- **Fixed.** Two `leep` commands run at once in one working copy could
  each save their own state over the other's: two `leep switch` runs left
  the files of both branches, and a `commit` could run in the middle of a
  checkout. Commands that change the working copy now hold `.leep/lock`
  while they run; `status` and `diff` wait for them, and reading commands
  such as `log` never wait. The lock is released when its process ends,
  even when killed.
- **Added.** `LEEP_LOCK_WAIT` sets how many seconds a command waits for
  the lock (10); after that it fails with exit 5, naming the command that
  holds it, and changes nothing. `bisect run` lets go of the lock while
  its command runs, so the command can run `leep` in the same folder.

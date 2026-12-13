### Same-size edits right after a commit or checkout are no longer missed
- **Fixed.** An edit that kept a file's size and landed in the same
  filesystem timestamp tick as the CLI's last save of `.leep/state.json`
  (common on ext4, whose timestamps advance once per kernel tick) left size
  and mtime as recorded, so `status` showed nothing and `commit` said
  "nothing to commit, working copy clean". Saving the state now marks such
  "racily clean" files to be rehashed next time, as git does with its
  index. The CLI writes a small `.leep/clock` file to read the
  filesystem's time.

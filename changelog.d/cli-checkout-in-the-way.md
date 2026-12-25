### A checkout names a file that stands where it needs a folder
- **Fixed.** `leep switch`, `sync`, `checkout`, `reset --hard` and `init`
  where the target needs a folder and an untracked or ignored file of that
  name stands in the working copy stopped with a raw "File exists" error
  after writing the files before it, and `switch` and `sync` left the
  checkout part way. They now look before the first write, name the file
  and change nothing, `--force` too; the file is never removed. `merge`,
  `cherry-pick`, `revert`, `stash pop` and `sync` with local changes
  already refused this way.

### A rename that changes only case, with an edit
- **Fixed.** Where the file system ignores case (macOS and Windows by
  default), a commit that renamed a file only in case and also changed it
  (`Read.txt` to `read.txt`) made `leep sync`, `checkout`, `switch`,
  `merge`, `land`'s carry and the other commands that write files refuse
  with "untracked file read.txt would be overwritten" or "read.txt changed
  while leep was downloading the files to write": their checks looked at
  the new name, which opens the old file until the command removes it.
  When the folder on disk spells the old name and not the new one, and the
  same command removes the old name, the checks before the first write
  now look at the old file instead, so an edit to it still stops the
  command. The file name is spelled as the commit has it afterwards, and
  so is a directory renamed only in case, unless its old folder still
  holds a file leep does not track (untracked or ignored): that file is
  kept, and the folder, and the files written into it, keep the old
  spelling. A checkout killed between writing the new name and saving
  its state now finishes when run again, also when such a leftover file
  kept the old folder's spelling; an edit made after the kill still stops
  it.

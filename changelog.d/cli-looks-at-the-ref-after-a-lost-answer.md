### A lost answer to a ref write is checked, not guessed
- **Fixed.** `leep branch NAME`, `leep branch -D NAME`, `leep switch -c
  NAME` and the ref `leep restack` makes read the ref once when the answer
  to writing it was lost or cut. Found where the write asked, the command
  goes on with a note (`switch -c` switches); otherwise it says the write
  may or may not have been done and that `leep refs` shows it. The write is
  never sent again.
- **Fixed.** A restack stopped after every copy was made, while making its
  ref, no longer speaks of conflicts: the refusals and `leep status` say
  that making the ref did not finish and that `leep restack --continue`
  finishes it.

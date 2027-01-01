### A lost answer to a ref write is checked, not guessed
- **Fixed.** `leep branch NAME`, `branch -D`, `switch -c`, `tag`, `tag -d`
  and the ref `leep restack` makes read the ref once when the answer to
  writing it was lost or cut, and never send the write again. A create
  goes on (`switch -c` switches) only when the ref stands where asked and
  was seen absent just before the write; otherwise it answers as a run
  again does, that the ref exists where this would have made it. A delete
  found gone says the ref is gone. Anything else says the write may or may
  not have been done and that `leep refs` shows it.
- **Changed.** Making a branch or a tag refuses an existing one before
  sending anything. A 429 or a refusal before any work is reported as it
  is, and a 500 of the server's own says that the server reported an error.
- **Fixed.** A restack stopped after every copy was made, while making its
  ref, no longer speaks of conflicts: the refusals and `leep status` say
  that making the ref did not finish and that `leep restack --continue`
  finishes it.

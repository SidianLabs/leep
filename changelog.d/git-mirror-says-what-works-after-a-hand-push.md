### The git mirror says what works after a hand push
- **Fixed.** On a push-only ref (no `--import`), a branch someone pushed to
  by hand no longer gets the advice to merge in git and push, which the
  mirror never landed. `diverged` and `remote-ahead` now give the steps
  that work: run the mirror with `--import`, or land the work in Leep,
  check with the quoted `git merge-tree` that Leep's side holds it, and have
  an operator run the quoted `git push --force-with-lease` with the exact
  remote tip, which drops what is not in Leep. With `--import` the advice
  stays as it was.

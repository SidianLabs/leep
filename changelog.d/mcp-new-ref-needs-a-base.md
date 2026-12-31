### leep-mcp: a commit that creates a ref needs a base
- **Fixed.** `leep_commit_and_land` onto a ref that does not exist, without
  `base`, in a repository that has `main`, is refused before anything is
  stored. Before, it landed a changeset with no parent, so the new ref held
  only the files the call listed. The refusal names the head to read and
  pass: the base the agent's session recorded, else `main`'s head. An
  import into an empty repository works as before.

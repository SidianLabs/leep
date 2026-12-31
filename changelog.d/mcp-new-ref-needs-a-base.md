### leep-mcp: a commit that creates a ref needs a base
- **Fixed.** `leep_commit_and_land` onto a ref that does not exist, without
  `base`, in a repository that is not empty, is refused before anything is
  stored. Before, it landed a changeset with no parent, so the new ref held
  only the files the call listed. The refusal names the head to read and
  pass: the base the agent's session recorded, else `main`'s head (saying
  when the session's base could not be read), or points to `leep_refs` when
  there is no `main`. `changeset`, and a call repeated after a refusal for
  review, no longer create a ref with a changeset that has no parent
  either. An import into an empty repository, and the
  first land onto `main`, work as before.

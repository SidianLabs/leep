### A land is refused when the reviews of its origins cannot all be read
- **Changed.** On a ref that requires review, a changeset that names more than
  64 origins (`leep.rebased_from`, theirs in turn included), or more than 16
  that others reviewed, is refused with the limit and what to do: land the
  change with `leep land --squash`, whose changeset names none, and have that
  one reviewed. `leep review status` says the same.

### A `gc` that stalls inside a delete can no longer delete a later upload
- **Fixed.** A `gc` whose delete stalled for over a minute lost its lease, and
  the delete could still go through after another `gc` had run and the same
  content had been uploaded again, or a new changeset had been built on a
  changeset being deleted. The content or changeset was then missing. A run
  now stops inside the stalled call.
- **Changed.** After a `gc` was killed or stalled inside a delete, the next one
  collect waits one `--fence` before it settles that delete. Until then
  uploads of the content, and creates, lands and ref moves naming a changeset
  in that delete, are told to retry (409). A condemn no longer ends that
  early.

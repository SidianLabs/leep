### Review requests close when their branch lands as a squash
- **Fixed.** A review request on a branch now closes as landed when the
  branch lands as one squash (`leep land --squash`) whose claim the server
  checked: the requests landing the branch itself would close, a request
  on a merge of main or followed by fixes included. A changeset merged in
  from another branch, and a squash without a checked claim, close
  nothing. Which changes may land does not change.

### `leep land --squash` names the restack first when main has the lower ref's files
- **Changed.** On a server that does not record what a squash holds, a
  refusal of `leep land --squash` for a branch stacked on a review ref
  that landed as a squash after main had moved named `leep merge main`
  first, as nothing showed the lower ref. It now looks at the branch's own
  commits: when main has every path one of them changed as that commit
  has it, it names `leep restack --onto main --as NAME --after ID` first,
  with ID the newest such commit, and the merge second.

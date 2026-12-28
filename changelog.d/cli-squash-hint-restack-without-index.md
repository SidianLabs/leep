### `leep land --squash` names the restack first when main has the lower ref's files
- **Changed.** On a server that does not record what a squash holds, a
  refusal of `leep land --squash` for a branch stacked on a review ref
  that landed as a squash after main had moved named `leep merge main`
  first, as nothing showed the lower ref. It now looks at the branch's
  eight oldest own commits: when main has everything changed between where
  the branch left main and one of them as that commit has it, it names
  `leep restack --onto main --as NAME --after ID` first, with ID the newest
  such commit, and the merge second. leep-mcp's answer says that main has
  the branch's files as of that commit.

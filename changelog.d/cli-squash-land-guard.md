### A squash guards the next land and takes a clean local merge
- **Changed.** After `leep land --squash` moves the working copy to its
  target, a plain `leep land` there is refused, naming the ref it would land
  on, until the ref is named once (`leep land --ref main`) or a `leep
  switch` settles it, as after a switch that failed. `land.require-ref`
  keeps its meaning.
- **Changed.** `leep land --squash` lands a merge of the target that is
  only local on the branch first, when every local commit is exactly the
  merge the server makes of the same parents, by a swap from the branch's
  head it read. A merge with resolved conflicts or edits is refused as
  before. It says that no check on the branch has seen the merged result,
  and `--json` adds `branch_moved: {ref, from, to}`. If the squash then
  stops, a note says where things stand, and running it again goes on from
  there.
- **Docs.** `docs/ROADMAP.md` ticks the guard and says which conflicts get
  their own code today.

### A land racing the changeset sweep keeps its copy's chain
- **Fixed.** A land that named a condemned middle copy after the sweep's
  collect had made its own mark, and before its deletes, could see that
  copy deleted under the copy the land had just made. A later land of the
  original was then not recognised and landed the change a second time.
  A land now rescues the rebase chains of its changeset and its stack
  before it replays them.

### A land or ref move racing the changeset sweep keeps its copy's chain
- **Fixed.** A land or a ref move that brought a copy of a copy onto a ref
  after the sweep's collect had made its own mark, and before its
  deletes, could see the middle copy deleted. A later land of the original
  was then not recognised and landed the change a second time. Lands and
  ref moves (including the git import's) now rescue the rebase chains they
  bring into the ref's landed-copy window. A delete that comes before the
  rescue still wins, and the original can then land again.

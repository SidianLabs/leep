### The live walk of a derived segment pass needs far less memory
- **Fixed.** The live walk of a derived segment pass (family `content-v1`,
  on by default) kept, for every version of every directory in the search
  retention window, the list of all its subdirectories. Its memory grew with
  the lands of the last 14 days times how wide their directories are: 60,000
  lands under directories of a few hundred took about 1 GB, and about 2 GB
  after 30,000 more, for up to two minutes, at most every 10 minutes while
  refs moved: enough to get a server with 2 GB killed. It now keeps each
  subdirectory once, so its peak grows with the distinct trees and files of
  the window. What it finds live is unchanged. A subdirectory held in
  several places, by several heads or by one head at two depths, may be
  numbered at another of them than before, with everything first found below
  it, so rows can sit elsewhere in new segments.
- **Fixed.** That walk, and search row retention's, read 1,024 tree nodes at
  once however large. They now read at most 64 at a time, fewer after wide
  ones, and hold at most 262,144 entries of stored trees and one such read.
  A read of 64 versions of one very large directory still holds all of them:
  about 1 GB at 100,000 entries.
- **Docs.** OPERATIONS, "Memory per process", and ADR 0106 state the walk's
  memory; ADR 0106 and ARCHITECTURE state the order of the keys.

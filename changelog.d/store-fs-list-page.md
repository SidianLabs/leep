### Listing a file:// blob store no longer grows with the square of its size
- **Fixed.** A page of `FsBlobStore::list_page` stat'ed every blob past
  its start in each shard directory it read, including those past the
  page's limit, which it then dropped: a full listing (GC's condemn and
  collect, `sync`, backups) cost about 1 + shard size / (2 x page size)
  stats per blob, each page stat-ing on average half a shard past its
  start: 1.14 at 10,000 changesets and 2.34 at 100,000 (simulated on the
  stores' directories with the old code's paging). It now reads and
  sorts a shard's names first and stats only those the page returns, one
  per blob. A blob deleted between the two is skipped and the next one
  taken, so a page is never shorter than the store allows. A file whose
  name spells the hash in upper case is no longer listed: the size and
  time are now read at the lower-case path, the only one `get` and
  `delete` use. Measured with the GC mark over SQLite and a local
  file:// store on 8 vCPU, warm: the incremental mark at 100,000
  changesets (694,000 blobs) went from 66 s to 34 s, the full mark from
  101 s to 76 s, and listing from 92 to 45 µs a blob. Reading a shard's names again for each page stays: about
  3.7 entries per blob at 100,000 changesets (simulated).

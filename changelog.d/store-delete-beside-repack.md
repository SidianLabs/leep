### A blob deleted while a repack publishes is deleted from the new pack too
- **Fixed.** A blob that garbage collection deleted at the moment a repack
  published a pack holding it stayed stored, and readable, until the next
  `gc`, which deleted it. A delete now looks at the packs again after it
  removed its copies, on the filesystem and in object stores.
- **Changed.** `gc` deletes blobs 64 at a time and looks for their packed
  copies once for all of them: 64 `LIST` requests for 2,000 blobs of a
  bucket instead of 2,000.

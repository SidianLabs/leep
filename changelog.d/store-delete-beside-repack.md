### A blob deleted while a repack publishes is deleted from the new pack too
- **Fixed.** A blob that garbage collection deleted at the moment a repack
  published a pack holding it stayed stored, and readable, until the next
  `gc`. A delete now looks at the packs again after it removed its copies,
  on the filesystem and in object stores, which is one more `LIST` per
  deleted blob of a bucket.

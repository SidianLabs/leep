### Loose-copy refreshes and a new `packs/` directory
- **Fixed.** On the filesystem store, a refresh of an existing loose blob
  checks that the file is still in place after setting its mtime, and
  writes the blob again if a repack moved it aside in between.
- **Fixed.** The first repack syncs the store root, where `packs/` is
  named, before it deletes loose copies; it synced `packs/` only.
- **Fixed.** A backup or restore into a filesystem store syncs the store
  root once it has copied its first pack file, since the copy may have
  made `packs/`; it synced `packs/` only.

### Loose-copy refreshes and the first repack's directory
- **Fixed.** On the filesystem store, a refresh of an existing loose blob
  checks that the file is still in place after setting its mtime, and
  writes the blob again if a repack moved it aside in between.
- **Fixed.** The first repack syncs the store root, where `packs/` is
  named, before it deletes loose copies; it synced `packs/` only.

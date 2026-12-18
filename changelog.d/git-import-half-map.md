### `leep-git import` repairs a half-written git map
- **Fixed.** An import killed by an early version could leave a commit marked
  as imported without the row that keeps its changeset from the changeset
  sweep. A later `import --set-ref` could then point the ref at a deleted
  changeset. Import now writes the missing row, or imports the commit again if
  its changeset is gone, and checks that the changeset is stored before it
  moves the ref.

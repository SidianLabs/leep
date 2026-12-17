### The next `gc` settles deletes that an interrupted one left open
- **Fixed.** When a `gc` died between deleting a blob and recording it, uploads
  of the same content were refused ("being garbage collected; retry"). Only a
  `gc` run after such a refused upload cleared that. The next run now does,
  without one, and says how many it finished.

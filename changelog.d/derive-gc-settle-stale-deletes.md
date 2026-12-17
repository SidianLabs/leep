### The next `gc` settles deletes that an interrupted one left open
- **Fixed.** When a `gc` died between deleting a blob and recording it, uploads
  of the same content were refused ("being garbage collected; retry") until
  two more `gc` runs had passed. The next run now settles it, and says how many
  it finished.

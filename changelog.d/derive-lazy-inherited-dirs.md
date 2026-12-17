### Reads of an unlanded changeset no longer lose a directory
- **Fixed.** On a busy server, reading or searching an unlanded changeset
  could answer 404 `not found: tree ...` although nothing was missing. It
  happened when the changeset inherited a directory from another unlanded
  one and the server's memory of who built that directory had been pushed
  out. The server now finds the builder again through the directories the
  read came by (ADR 0069).

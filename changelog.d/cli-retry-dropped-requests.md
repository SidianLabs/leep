### A lost connection no longer fails a command that can safely ask again
- **Changed.** When a connection is lost before the answer, `leep` sends
  reads, blob uploads and changeset uploads again, up to twice, after a
  short pause. Lands were resent already, under their land id. A refused
  connection or a timeout is still reported at once.

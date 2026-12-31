### Pack entries are checked against what they decode to
- **Fixed.** A pack index that names a wrong length for an object, however
  large, makes reading it a storage error. Decoding reserved the whole
  named length first, so a huge one panicked or aborted the process. An
  object up to 64 MiB decodes as before; a longer one is streamed into a
  buffer that starts at 64 MiB and grows with what is decoded, never past
  the named length, while the streaming decoder keeps its own window of up
  to 128 MiB.
- **Fixed.** `blob_intact`, and the blob sync's check of tree nodes, hash
  a tree node's bytes as stored, as reads do. A node with bytes after its
  encoding decoded to the right node and counted as intact; the sync now
  reports it corrupt and does not copy it.

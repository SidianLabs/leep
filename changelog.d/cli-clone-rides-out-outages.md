### Downloads ride out a server that stops answering
- **Changed.** `clone`, `checkout`, `switch`, `sync` and the other commands
  that download files wait out a server that is not answering (no
  connection, a stall, a 502, 503 or 504) for up to 60 s since the last
  download that succeeded, say so once on stderr, and on giving up say how
  many files are already in the cache and to run the same command again.
  A download waits 60 s for an answer and 30 s between pieces, so a stall
  fails in seconds and a slow link that still sends is never cut off.
- **Changed.** A batch download is read as it arrives: each blob is cached
  once whole, and memory holds one blob, not the whole answer.
- **Fixed.** A full disk names the file and whether it was the cache or the
  working copy, with the way to make room; a failed cache write leaves no
  temporary file, and `leep cache prune --all` removes those older ones left.

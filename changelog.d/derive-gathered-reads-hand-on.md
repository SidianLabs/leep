### Reads sent together do not depend on the one that sends them
- **Fixed.** Blame sends the reads of its parts to the store together, and
  one of them does the sending. If that read is given up, another now takes
  over. Before, the others could be left waiting, or fail with "a batched
  read was dropped". No blame is known to have met this.

### `leep log` of a busy file or folder reads its history in batches
- **Changed.** A path's log no longer waits for four to six reads per
  change, one after another: after the first 8 changes the history below is
  followed in up to 64 places at once and the reads are gathered. On a store
  of 68,000 lands, the 1,428 changes of one file took 1.2 s instead of 3.5 s
  on a new server, and with a database 1 ms further away (and small caches)
  3.9 s instead of 30 s. One author's 2,555 changes to a file with 20,400
  took 2.0 s instead of 15 s. Logs of up to about 20 changes cost what
  they did. While more path logs, blames and searches run than half the
  processors, logs are read as before. Entries, order and cursors are the
  same.
- **Fixed.** `Server-Timing` of a path log counts its reads of the path
  index too.

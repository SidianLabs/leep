### The derived segment compactor no longer stops requests
- **Fixed.** With derived segments on (the default, `build`), a server with
  a large store could stop answering every request while the compactor
  looked for rows to seal. At 50,000 lands on 2 processors that took about
  40 s, and a quiet server answered nothing during it in 4 of 7 runs; at
  10,000 lands it took about 1.2 s. It depends on chance: requests go on if
  another worker thread is awake when it starts. More processors do not
  protect: a small program with 8 workers stopped the same way. The
  compactor looked up each unsealed code search row in every live segment,
  once for each of the three columns the row lacks, and then did not use
  the answer. No data was lost. By reading the history, servers built since
  the code search segments of 2026-11-16 (ADR 0106) are affected, quiet
  ones too; the look-ups themselves came the same day with `changeset-v2`
  (ADR 0105).
- **Changed.** What a listing seals is chosen in one walk over the sealed
  keys. The rows sealed are the same.
- **Changed.** Passes run on a blocking thread, not on the runtime's
  workers, so their other long stretches (reading a page of rows, walking
  the heads' trees) hold up no request either. A server that ends stops its
  pass before it exits and waits for it, a fraction of a second.

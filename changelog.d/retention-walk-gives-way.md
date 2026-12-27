### The search retention pass no longer stops requests
- **Fixed.** The hourly pass that retires code search rows walks the trees
  of every head of the last 14 days. When the blob cache (`--cache-bytes`)
  held their nodes, it read them without waiting once and held one of the
  server's worker threads meanwhile: 2.6 to 6.5 s at 7,900 heads with a
  1 GB cache, where a quiet server answered nothing for 5.4 to 6.4 s in 3
  of 5 walks. With the default 256 MB the hold was mostly 0.1 to 0.2 s, and
  1.9 s and 5.1 s in two walks. The walk now gives way before every read
  of at most 64 nodes. So does the walk of expired directory filters, which
  runs on a worker only with derived segments off; there the longest hold
  seen was 0.15 s, and no stop.

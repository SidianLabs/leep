### A refused land sent `Retry-After: 0` is resent at a jittered time
- **Fixed.** A land refused with `Retry-After: 0` (from a proxy or another
  server; Leep's own server sends at least 1) was resent after exactly
  100 ms by every client, because the jitter was added before the 100 ms
  floor and half of nothing is nothing. The floor is now jittered like any
  other wait, 100 to 150 ms, so clients refused at once do not all come
  back at once.

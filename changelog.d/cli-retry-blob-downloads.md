### Checkouts retry a failed blob download
- **Fixed.** A checkout (`leep init`, `switch`, `checkout`, `sync`) no
  longer fails outright when one blob download hits a transient error. A
  download that gets no answer, times out, or is answered 5xx or 429 is
  tried up to four times, waiting 0.25 s, 0.5 s and 1 s (plus jitter, or
  the server's `Retry-After`, at most 10 s) and saying so on stderr. A 4xx
  such as 401 or 404, or content that does not match its hash, still fails
  at once. The checkout stays all-or-nothing: nothing on disk changes
  until every blob is in.

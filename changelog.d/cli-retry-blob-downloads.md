### Checkouts retry a failed blob download
- **Fixed.** A checkout (`leep init`, `switch`, `checkout`, `sync`) no
  longer fails outright when one blob download hits a transient error. A
  download that gets no answer, stalls, or is answered 5xx is tried up to
  four times, waiting 0.25 s, 0.5 s and 1 s plus up to half again at
  random (never less than a stated `Retry-After`) and saying so on stderr.
  A 4xx such as 401 or 404, or content that does not match its hash,
  still fails at once. The checkout stays all-or-nothing: nothing on disk
  changes until every blob is in.
- **Fixed.** A stalled blob download now gives up after 30 s plus 1 s per
  32 KiB of the file (at most 300 s, reached at 9 MiB) instead of always
  the client's 300 s, so a hung server fails a checkout of small files in
  about two minutes rather than twenty; large files keep the full 300 s.
- **Fixed.** Once one download has failed for good, the others stop
  retrying, and the checkout reports that failure rather than another
  blob's last transient error.
- **Changed.** A 429 is retried in one place only, the client, after its
  `Retry-After` plus up to half again at random, so parallel downloads
  limited together do not all return together; a reported 429 keeps
  `retry_after_ms` in `--json` errors. A `Retry-After` over 10 s fails the
  download with that advice instead of being cut short.

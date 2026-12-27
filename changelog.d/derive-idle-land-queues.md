### A server forgets the land queues of refs nobody lands on
- **Fixed.** A server kept a land queue, about 4 KB, for every ref it had
  landed on since it started: 100,000 refs held 373 MiB. Every 10 minutes it
  now drops those of refs without a land for 10 minutes. The next lands on
  such a ref that are based on an older head than the current one replay the
  slow way, as they do after a restart.
- **Fixed.** With several servers on one store, a server also kept the last
  lease it had read of every ref another server leads. It keeps those of the
  last 2 seconds, the time a lease lasts.

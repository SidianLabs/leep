### A commit waits for a busy server as a land does
- **Fixed.** `leep commit`, a checkout and the update of the working copy
  after a land no longer fail when the server refuses a request because its
  body budget is spent (`503` with `Leep-Refused: body-budget`), which a crowd
  of reads does too. `leep` sends each request again after `Retry-After` for
  up to 5 minutes, as it does a refused land, and then says that nothing was
  done. A commit gave up at the first refusal, a read after four. The working
  copy stays locked while its command waits. A commit whose own files are more
  than the budget holds at once sends fewer at a time. A large file goes again
  less often, and at most 2 GiB of it in all, when a proxy in front takes it
  whole before the server can refuse it.

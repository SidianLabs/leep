### A stopped identity create leaves SQLite usable
- **Fixed.** In the SQLite store, creating an agent identity whose caller
  went away or whose commit failed left its transaction open on a pooled
  connection. Other writers then found the database locked, and later writes
  on that connection were answered and lost. Such a create is now rolled
  back. No route or command creates identities yet.

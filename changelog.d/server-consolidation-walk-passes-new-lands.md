### The background repack's walks see lands that arrive during a check
- **Fixed.** The consolidation of delta packs (ADR 0107) walked from the
  ref heads through what the check had listed before the walk. A land
  that arrived in between stopped the walk at its head, so it found
  nothing to gain and remembered that, for the largest pack as long as
  the server ran: the frames a delta run had stored whole during steady
  lands were never compressed, and the store kept more bytes per land
  than it needed (issue 301, the flaky `storage_size` test).
  Where the walk would stop, it now goes through a root tree that is
  loose now or in a pack written since the listing, and a walk that
  stops at a head it could not place is not remembered as exact.
- **Fixed.** The automatic delta repack's own walk had the same fault: a
  land between the check's listing and the walk stopped it at that head,
  so the run listed none of its loose objects and stored them all whole,
  and a run over its batch's room took its objects in hash order instead
  of the oldest first. It now passes such a head the same way, and
  enters that land's tree, so the objects of it the check had listed
  (stored before its root tree) are compressed against their previous
  versions instead of stored whole.

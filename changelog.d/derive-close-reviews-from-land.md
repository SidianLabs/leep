### Landing reads less while a review request is open
- **Fixed.** After every land onto a ref with an open review request, the
  task that closes satisfied requests read the newest 64 ref log entries to
  find the head the land moved from. When lands came faster than that task,
  the entry was out of reach and it walked back over up to 256 landed copies
  instead, and could time out without closing anything. It now takes the
  head from the land itself, as the `ref.landed` event already did. A
  request whose land's ref log entry was already out of reach now closes by
  the same rules as any other, the requester rule included, where it stayed
  open before. With one request open, 20,000 lands by 256 agents at once on
  PostgreSQL spent 12 s of database time instead of 51 s and took 51 s
  instead of 57 s. The log is still read when the land does not know that
  head: it moved nothing, its commit's outcome was unknown and the retry
  found the change on the ref, or its answer was rebuilt from a land id's
  record.
- **Changed.** Servers with `--land-coordination on` hand their hooks what the
  land read too, and a land of a changeset without `agent.session` starts no
  session hook.

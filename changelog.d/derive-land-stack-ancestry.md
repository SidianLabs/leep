### Lands of long stacks forked far below
- **Changed.** A land finds where its stack joins the ref's history with
  one walk of the ref's history per attempt, kept for the whole stack,
  instead of one search per stack member, which walked the ref's history
  down to each member: a stack of 200 forked 20,000 changesets below the
  ref took seconds in the ref's land queue. Only the ref's side is
  walked, so a land on a long branch whose earlier pieces landed as copies
  costs what it did. The stack it replays is the same.

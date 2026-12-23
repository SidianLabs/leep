### Lands of long stacks forked far below
- **Changed.** A land finds where its stack joins the ref's history with
  one walk per attempt instead of one per stack member, which walked the
  ref's history down to each member: a stack of 200 forked 20,000
  changesets below the ref took seconds in the ref's land queue. The
  stack it replays is the same.

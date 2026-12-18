### A change copied twice is not landed again
- **Fixed.** A change the server had rebased twice (through a review ref
  and then onto `main`, or replayed onto git's history twice by the mirror)
  could be landed a second time by work built on the original. A land now
  follows such copies back to the original, through chains of up to 64
  copies. It follows only copies with the original's author, time and
  message, so other changes on the ref cost nothing. A longer chain is
  refused (400, saying to rebase onto the ref's head), and a stored rebase
  record that cannot be read fails the land (500), rather than guess.
- The chain holds while its middle copies are kept. The sweep keeps the
  original of each copy near a ref's head, so a change copied twice is
  covered; in a longer chain a middle copy can be swept after the
  retention, and work built on the original can then land it again, as
  before this fix.
- **Tests.** The mirror end-to-end tests report every change found on
  `main` more than once, with ids, parents and origins, and print the
  mirror's log tail when they fail.

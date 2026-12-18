### A change copied twice is not landed again
- **Fixed.** A change the server had rebased twice (through a review ref
  and then onto `main`, or replayed onto git's history twice by the mirror)
  could be landed a second time by work built on the original. A land now
  follows such copies back to the original, up to 64 rebases deep, and
  past that refuses with a conflict that says to rebase onto the ref's head.
- **Tests.** The mirror end-to-end tests report every change found on
  `main` more than once, with ids, parents and origins, and print the
  mirror's log tail when they fail.

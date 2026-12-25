### Labelling a build you deploy
- **Docs.** `docs/DEPLOY.md` says how to label a build you deploy. Check
  that the checkout is clean, take `LEEP_BUILD_SOURCE` from its own base,
  and build in a target directory of its own. The page also says what to do
  when the checkout is not clean. Two checkouts that share a target directory
  can reuse each other's output, and with it the other's label or no label.
  `docs/OPERATIONS.md` and `docs/RUNBOOKS.md` point to that page.

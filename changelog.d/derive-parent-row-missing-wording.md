### Say what a parent row missing during a derivation may mean
- **Changed.** When a derivation finds a parent's row gone that its walk
  took as derived, the error now names the child too. It says the row may
  be in a derived segment this process has not loaded yet, or in one whose
  read failed and is left out of the view for a while, so a later try may
  find it. For a row that stays missing it names `leep-server verify` and
  `leep-server repair rederive --kind <kind>`. It was
  "`<kind>` missing for `<parent>`".

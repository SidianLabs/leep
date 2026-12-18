### Say what a parent row missing during a derivation usually means
- **Changed.** When a derivation finds a parent's row gone that its walk
  took as derived, the error now names the child too. It says the row is
  usually in a derived segment this process has not loaded yet, so a later
  try finds it, and that `leep-server verify` and `leep-server repair` are
  for a row that stays missing. It was "<kind> missing for <parent>".

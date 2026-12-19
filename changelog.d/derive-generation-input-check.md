### A wrong parent generation row is refused
- **Changed.** A create, and a derived range, check a parent's `generation`
  row against its own parents' rows before deriving from it, and refuse a
  row that breaks the rule, naming `leep-server repair rederive --kind
  generation`. At create, the extra rows come in the read it already makes.
- **Added.** `leep_generation_input_mismatches_total` counts the rows
  refused.

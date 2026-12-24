### A land can be checked without landing it (server core)
- **Added.** `Repo::land_check_facts` answers what a land of a changeset
  onto a ref's head now would answer (would land, as which copy;
  conflicts; refused), storing and moving nothing (ADR 0060 section 3).
  Lands and checks run one shared step, `land_one`. The route and
  `leep land --check` come next.

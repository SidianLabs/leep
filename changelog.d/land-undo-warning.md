### A land that undoes landed work says so
- **Added.** `leep land` warns on stderr when a file would go back to what it
  was before a recent change on the target, as happens when an old copy of it
  is committed on a new base. The land goes on. `--json` adds `undoes`.
- **Added.** `GET /v1/undoes/{id}?ref=main` answers which files and which
  changes those are.

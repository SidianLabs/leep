### The land answer says what it left out
- **Added.** A landed `POST /v1/land` answer now says whether the land
  moved the ref (`moved`) and which changesets of its stack it left out
  because the ref's history already had them (`skipped`, each with a
  reason and the changeset behind it). Both are additive and absent from
  older servers; `skipped` is also absent from an answer rebuilt from a
  land id's record and wherever the server cannot name every member it
  left out (ADR 0135).

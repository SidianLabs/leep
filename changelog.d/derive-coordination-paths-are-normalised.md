### Session, note, event and context paths take the path forms the other reads take
- **Fixed.** A session's scope and claims, `leep who PATH` and
  `GET /v1/sessions?path=`, `leep watch --path` and `GET /v1/events`,
  note paths and planned anchors and their `?path=` filter, and the paths
  of `leep context` and `POST /v1/context` drop empty and `.` components,
  so `src//a`, `src/./a` and `/src/a` name `src/a`. Before, only a leading
  `./` and a trailing `/` were dropped, and these forms answered 400.
  Paths accepted before are stored and matched as before, and a value
  that names the root keeps its answer: a filter leaves out `""`, `/` and
  `./`, and `.` is refused. `leep session update` adds and drops paths by
  the same reading. An agent's path-scope grant keeps its own, stricter
  rule.

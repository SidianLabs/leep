### Answers from a gateway in front of the server
- **Fixed.** An answer that did not come from leep-server, such as a
  gateway's 502, 503 or 530 page or its JSON while the server is stopped,
  is one line, `HTTP 502 Bad Gateway from something in front of the Leep
  server, not from Leep`, with at most 160 characters of its text and no
  HTML; a 530 no longer reads `<unknown status code>`. An answer counts as
  leep-server's when it has a `Leep-` header, or echoes the request id
  with a body that is not a page. Exit codes and `--json` fields are
  unchanged. Only a 5xx hint says the server may be stopped or restarting,
  and the hint asks for the request id only when the server's own answer
  carried it.
- **Fixed.** A gateway's page or JSON at `GET /v1/ready` is no longer
  taken for a server too old to name features: the features come from the
  headers of the server's other answers, and a command fails only when
  neither names them. `leep land` run again during a stop no longer says
  "this server does not record land ids" and drops the land id it kept,
  which could have landed it twice; a proxy that does not pass
  `/v1/ready` on no longer stops `sync` or `land`.
- **Fixed.** A land whose answer was cut, or could not be read, keeps its
  land id, so running it again lands it once. A kept id ends only with
  leep-server's own answer: a gateway's page in a later run (a login that
  ran out, a 403) no longer drops it.
- **Changed.** A land whose answer was lost says that it may have been
  carried out and names the command that lands it once: the same `leep
  land` from the same working copy, or for `--squash` the same `leep land
  --squash` from the same branch. A land refused at connect says only that
  it was not sent.

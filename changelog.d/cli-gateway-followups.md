### Lost lands behind a gateway that echoes request ids
- **Fixed.** Whether a land reached leep-server is now taken only from a
  `Leep-` header. A gateway that echoes the request id could make its JSON
  refusal read as the server's, and a land whose earlier attempt timed out
  then dropped its land id, so the next `leep land` could land it twice.
  An older server without the header counts as something in front, which
  keeps the id.
- **Changed.** When a land id kept from an earlier run stays kept because
  something in front of the server refused this run, or the server could
  not be reached, `leep land` says, after the error's own hint, that
  the earlier land may have been carried out and that the same command
  lands it once when it gets through.

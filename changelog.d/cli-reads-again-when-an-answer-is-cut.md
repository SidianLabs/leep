### A read whose answer breaks off is asked again
- **Fixed.** When the answer to a read (`GET`) stops before its end, for
  example because the connection closed part way through, `leep` and
  `leep-mcp` now send the read again, as they already did after a lost
  connection: at most twice more, after about 200 ms and then 400 ms. No
  new try starts after the caller's own time limit. Before, the command
  failed at once with `bad response from server: error decoding response
  body`. An answer that arrives whole but does not decode is still
  reported at once. This change sends only reads again. An index-backed
  read keeps one wait for a lagging index (`LEEP_INDEX_WAIT`) over all
  its tries.

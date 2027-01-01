### A lost answer is told as lost, not as a wrong address
- **Fixed.** When the connection closes before a request's answer came,
  or its answer breaks off, `leep` now says so ("the connection to … was
  lost before its answer came", "the answer from … was cut off after N
  bytes") instead of "cannot reach … check the URL" or "bad response from
  server". The hint says that a failed read can be run again, and that a
  write may or may not have taken effect, with the commands that show
  which. A 502 or 504 from a gateway counts as such a lost answer for
  `leep note add` and `leep session start`. A server that answered earlier requests and
  then refuses connections is told as having stopped answering, not as a
  wrong address.
- **Fixed.** A write that is safe to send twice (an upload, a new
  changeset) is sent again after a cut answer, as after a lost
  connection. Other writes are still sent once.
- **Fixed.** `leep rebase` and `leep restack` no longer stop when one
  `GET /v1/ready` loses its connection: it is sent again as other reads
  are.
- **Fixed.** `leep review approve` on a stack no longer says the ref is
  "now approved" when an approval failed, and an approval whose answer
  was lost but which the server recorded counts as made.
- **Changed.** `leep note add` and `leep session start` whose answer was
  lost say how to see whether the note or session was made before
  running again, since running again makes a second one.

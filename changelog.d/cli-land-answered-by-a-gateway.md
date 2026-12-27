### A gateway's answer to a land no longer reads as nothing landed
- **Fixed.** A gateway can answer a land after it passed it on, with any
  status: nginx gives a 404 when the page for its own error is missing.
  `leep land`, `leep_commit_and_land` and the other tools that land now say
  that the land may have been carried out, keep its land id and finish it
  without landing twice. Before, a 4xx was taken to mean that nothing had
  landed, and a repeat could land the work twice.
- **Changed.** This includes a gateway's login page (401, 403): the error says
  first what to do about the login and that the answer came from something in
  front of the server.
- **Changed.** A server from before Leep's version header cannot be told from
  a gateway, so its refusals of a land say this too, except the ones that name
  Leep's own reason (a missing review, signature or ref, a ref that moves only
  by promotion).

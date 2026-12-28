### On Linux, callers past the connection cap wait instead of failing to connect
- **Fixed.** At `--max-connections` further connections wait in the kernel's
  listen backlog, but the server asked for room for only 128. Everyone past
  that got no answer to the connect, and `leep` gives up on one after 10 s.
  The server now asks for as many as the system allows: on Linux
  `net.core.somaxconn`, 4096 by default since Linux 5.4; macOS stays at 128.

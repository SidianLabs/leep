### leep-mcp: a line that is not UTF-8 no longer ends the session
- **Fixed.** `leep-mcp` reads stdin as bytes. A line that is not UTF-8 is
  answered with a JSON-RPC parse error (`-32700`, `id` null), as a line
  that is not JSON already was, and the session goes on. Before, one such
  byte from a client ended the process with exit 1, and the conflict ids
  the session remembered were lost.

### The squash's plan reads only the server
- **Changed.** `leep land --squash` decides what it makes (its base, its
  changes, and every refusal) in a part that reads only the server, apart
  from what needs the working copy. Nothing changes for users; leep-mcp can
  now make the same squash without a working copy.

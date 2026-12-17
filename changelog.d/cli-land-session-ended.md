### `leep land` says a session ended only when it did
- **Changed.** `leep land` asks the server about the session and prints
  `Session KEY ends with this land` only if this land ended it. It used to
  print a hedged line after every land that recorded an agent session. A
  session nobody started by hand is told that the next commit starts it
  again.

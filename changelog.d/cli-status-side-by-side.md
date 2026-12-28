### `leep status` asks the server its questions side by side
- **Changed.** `leep status` sent its server questions one after another, so
  on a server with a few hundred milliseconds per request it took seconds.
  It now asks them side by side, at most four requests at once, and prints
  only once every answer is in, so the output is the same whatever order
  they come in. A busy answer is waited out once for all the questions,
  which then go one at a time until the server answers again. A busy
  answer whose `Retry-After` goes past status's 5 s holds up only the
  question it answered.

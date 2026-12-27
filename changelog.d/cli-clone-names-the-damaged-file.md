### A file that cannot be downloaded is named
- **Changed.** When clone, init, checkout, switch or sync cannot download a
  file's content (no such blob on the server, content that does not match
  its hash, or every try failed), the error names the file as well as the
  blob, and how many more files share that content:
  `(downloading blob HASH, the content of src/a.rs and 2 more files with
  the same content)`. `--json` adds `blob`, `path` and `more_paths` to the
  error. When the server answered 500 for that blob at every try, the hint
  no longer says to run the command again: it says the server's operator
  can find damaged objects with `leep-server verify --rehash`, and gives
  the request id. A refused token, a full cache disk and the like name no
  file. Commands that read single files (`restore --source`, `resolve
  --ours`/`--theirs`, `restack`) still name only the blob. The retries and
  the exit code (3) are unchanged.

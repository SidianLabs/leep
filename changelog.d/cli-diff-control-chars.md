### File lines shown escaped on a terminal
- **Changed.** `leep diff`, `show -p`, `review show --diff`, `log -L`,
  `blame` and `cat` show the control characters, bidirectional controls
  and invisible characters of a file's lines escaped (`\u{1b}`,
  `\u{202e}`) when the output is a terminal or colour is on, by the one
  table `search` also uses, with a note on stderr once the output is done.
  Into a file or a pipe, and in `--json`, the bytes are as stored.
- **Changed.** `search` also escapes the zero width space, the word
  joiner and invisible operators, the tag characters, and a byte order
  mark anywhere but at the start of a file.
- **Changed.** `leep cat` to a terminal refuses a binary file (exit 1);
  `--raw` writes its bytes anyway.

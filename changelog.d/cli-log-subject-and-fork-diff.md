### `leep --json log` subjects and `leep diff A...B`
- **Added.** Each `leep --json log` entry carries `subject`, the message's
  first line without a trailing carriage return, beside the server's
  fields.
- **Added.** `leep diff A...B` shows what `B` changed since it forked from
  `A` (from their merge base to `B`), as git's three dots do; an empty side
  is `@`.

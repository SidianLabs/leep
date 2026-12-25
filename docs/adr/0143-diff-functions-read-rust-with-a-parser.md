# 0143. `leep diff --functions` reads Rust with a parser
Status: Accepted
Date: 2026-12-25

## Context
An agent reviewing another worker's change asked for the functions it
touches: per file, and per hunk ([ROADMAP](../ROADMAP.md), M7). git finds
a hunk's function by the nearest earlier line above the hunk that matches
a pattern for the language. Measured on Leep's last 200 non-merge commits
that touch `.rs` files (7,121 hunks, 3 lines of context), against a
parser's answer:

- git's rule names the same function in 70.1% of hunks. It names another
  in 21.6% (a hunk that starts in the previous function's tail, or in the
  next one's doc comment), a function for a line in none in 6.7% (a
  struct's field), and misses one in 1.5%. It cannot tell when it is wrong.
- A careful pattern (start at the first changed line, give doc comments and
  attributes to the item after them, end a function at a `}` at its
  indentation) agrees with the parser in 99.7%. It misses nested functions
  and one-line ones, relies on rustfmt's layout, and also cannot tell.

The script compared each hunk's first changed line with the innermost
function the parser finds there.

## Decision
- `leep diff --functions` reads Rust (`.rs`) with `syn` 2 (features
  `full`, `parsing`, `printing`, `visit`; no `proc-macro`) and
  `proc-macro2` with `span-locations` for line numbers, in the new module
  `leep_cli::source_items`. It answers two questions: the items of a file
  with the lines each spans, and the innermost item holding a line. Every
  other file, and a file that is binary, too large, too deeply nested or
  does not parse, is `unknown` with that reason, never a guess, and never
  changes the exit code.
- **Items** are functions (free, in an impl, in a trait), impl blocks,
  traits, modules, structs, enums, unions, consts, statics, type aliases,
  the functions, statics and types of an `extern` block, and macros (`macro_rules!` by its name, another call at item level by the
  macro it calls). An item spans its doc comments and attributes. Its name
  is its path: `impl Client > fn run`, `impl Display for Thing > fn fmt`,
  `mod tests > fn one`; an impl names its type's last path segment without
  generics, `_` for a type that is not a path. Items made by a macro are
  not seen.
- **Changed** means a changed line falls in the item: a removed line is
  looked up in the old file (under the old path of a rename), an added one
  in the new. The innermost item counts. An item is `added` when no item of
  its path is in the old file, `deleted` when none is in the new one,
  `changed` otherwise. A function that only moved shows as the diff shows
  it. Changed lines in no item are `outside`.
- **Two items of one path** in a file (two `cfg` variants of a function, two
  impl blocks of one type) are not paired across the sides, as nothing says
  which is which: each is listed once per side it is changed on, with its
  lines, and `repeated: true`.
- **Hostile files.** A file over 1 MiB is `too large`. Before the parse,
  a bound on the tree's depth is read from the tokens without recursion
  (`source_items::depth_bound`: per bracket, the longest run of tokens
  plus the deepest bracket in it). A run ends where a statement, an item
  or a match arm's pattern ends (`;`, `=>`, a word after a `}`), and at a
  comma only where no generics are open and no `|` came since the
  statement began: generics and closure parameters are not brackets, and
  nesting goes on across their commas. What `<` and `|` open is also
  counted from the statement's start and added, `<` twice. An attribute
  neither counts nor ends a run, as attributes are read in a loop; its
  bracket counts as a group. A long list of comparisons in one bracket may
  then be refused, which is safe. A file over 2,000 is `too deeply
  nested`. Two tests compare the bound with the tree's real depth: trees
  generated from every piece that nests reached at most 0.54 of it, and a
  search over random shapes (one to six of about 50 pieces, punctuation,
  names, attributes, closures, generics, groups and keywords, repeated 20
  and 60 times in an expression, a type and a pattern) found none deeper
  than the bound in 1,000,000 shapes. The parse, the walk and the drop
  of the tree run on a thread with a 256 MiB stack, reserved, not
  committed. A unit of the bound costs at most about 31 KB of stack in a
  debug build (the largest n of each hostile shape that parses on an
  8 MiB stack, divided into it: a reference type `&&&…u8` is the deepest
  per unit, generics with commas about 25 KB), so 2,000 needs about 62 MB.
  Leep's own files reach 314. proc-macro2's lexer and its drop of a token
  stream do not recurse. A thread that cannot be started leaves the file
  `unknown` (`no thread to read it`); at most 8 files are read at once.
  A name holds the names around it, so a long outer name around many
  items would grow as their product: the walk adds up the names' bytes
  before it builds each, and past 8 MiB a side the file is `unknown`
  (`names too long`). Leep's own files need at most 13 KB. Everything
  else grows with the file or the change alone: which item holds a line
  is a table built once, a hunk lists each item once, and the output names
  each item once per side.
- A symbolic link is `unknown` (`a symlink`), whatever its name. A file
  whose content did not change (a change of mode, an exact rename) has no
  items, and is not `unknown` in any language.
- **Text.** In place of the patch, each file (` (new file)`,
  ` (deleted)`, ` (renamed from OLD)`), then its items indented,
  `STATUS ITEM`, escaped as paths are. With `--stat`, under each file's
  stat line. The patch text is unchanged: nothing after the second `@@`
  (ADR 0142); `--json` gives the mapping instead.
- **JSON.** `--json --functions` adds `functions`, one object per file:
  `{path, from?, file: "added"|"deleted"|"renamed"|"changed", unknown:
  null|REASON, items: [{item, kind, status, old: [A,B]|null, new:
  [A,B]|null, repeated}]|null, hunks: [{old_start, old_lines, new_start,
  new_lines, items: [INDEX], outside}]|null, outside}`. A hunk's numbers are
  its `@@` line in the patch; its `items` index the file's `items`. It sits
  beside the diff's other fields: `--stat`'s, `--patch`'s `patch`, the
  working copy's `diff`.
- For revisions, `--functions` alone downloads only the `.rs` files, both
  sides.

## Consequences
- `leep-cli` depends on `syn`, `proc-macro2` and `quote` at run time
  (already in the lock file as build dependencies of derives; MIT or
  Apache-2.0). The release `leep` on Linux x86-64 grows from 17,743,776
  to 19,580,192 bytes (stripped, 13,931,728 to 15,410,968: 1.48 MB, 11%).
  With resolver 2, `span-locations` does not reach the proc-macro build.
- Parsing takes about 4.7 ms per 1,000 lines (all 637 of Leep's `.rs`
  files, 436k lines, in 2.05 s), so files are parsed on all cores. On the
  last 200 changesets of `main` (773 files, 448 of them Rust, about
  650k lines on the two sides), `leep diff` takes 1.6 to 1.9 s against
  the server and `leep diff --functions` 1.8 to 2.3 s, using 3.6 s of
  CPU on 8 cores and 128 MB of memory.
- The same module can answer `leep log -L` (an item's lines at each
  revision) and the MCP diff tool, which depends on `leep-cli`; neither is
  built here. Other languages, pairing renamed functions, names after `@@`
  and function overlap between refs are left out.

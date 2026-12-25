# 0142. Diffs print as git prints them
Status: Accepted
Date: 2026-12-25

Amends the "Clients" paragraph of [ADR 0016](0016-rename-detection.md):
`leep diff` no longer prints `renamed: A -> B (N%)`. Detection, the
`/v1/diff` rename list and `leep status` stay as ADR 0016 has them.

## Context
`leep diff` and `leep show -p` printed three shapes: plain `---`/`+++`
blocks; blocks headed `diff --git` when any file of the patch needed a
mode; and leep-only lines, `renamed: A -> B (N%)` and `mode change P:
regular -> executable`. `git apply` refuses the leep-only lines. A file
that became a symbolic link printed as a mode change and a hunk, which
`git apply` takes as a regular file. `--binary` wrote no `index` line, so
`git apply` refused its binary part. `show -p` and `review show --diff`
built their text without the rule that heads every block. Agents and
people hand these patches to git and to each other, so a second dialect
costs every reader.

## Decision
One writer (`leep_cli::fmt::git_block`) prints every block of `leep diff`
(working copy and revisions), `leep show -p` and `leep review show --diff`
as `git diff -M` prints it:

- Every block starts with `diff --git a/P b/P`. Paths are C-quoted where
  a control character, `"`, `\`, a bidirectional mark or a separator
  needs it, with git's escapes: `\a` `\b` `\t` `\n` `\v` `\f` `\r` `\"`
  `\\`, octal for the other control characters and for the bytes of a
  mark or separator. Other UTF-8 is left as it is, which is git with
  `core.quotePath=false`; git's default writes every non-ASCII byte in
  octal. "As git prints it" here means git with that setting. `git apply`
  reads both.
- Then git's header lines, in git's order, modes in octal (`100644`,
  `100755`, `120000`): `old mode`/`new mode`; `deleted file mode`/`new
  file mode`; `similarity index N%`, `rename from`, `rename to`; and
  `index A..B[ MODE]`, the git blob ids of the two sides, all zeros for a
  missing side, `MODE` when it did not change. N is leep's score (ADR
  0016), which can differ from git's; `git apply` does not read it.
- No `index` line where the content did not change: an exact rename or a
  change of mode only is its header lines alone.
- Ids are 7 hex digits; under `--binary`, a block carrying binary content
  has them in full, as `git diff --binary` writes them and `git apply`
  needs them there. Text blocks keep the short ids, as in git.
- A change between a file and a symbolic link is a delete block and then
  an add block for the same path.
- Hunks as before: 3 lines of context, no function name after `@@`, and
  `\ No newline at end of file`. A `---`/`+++` name with a space ends in a
  tab, as git writes it.
- A file is binary when its content is not UTF-8 or holds a NUL byte
  anywhere, as before this decision. git looks only for a NUL in the first
  8000 bytes, so git prints Latin-1 text, for example, as lines where leep
  prints `Binary files ... differ`. leep keeps its rule: its line diff
  works on UTF-8 text.
- A binary file without `--binary` is `Binary files a/P and b/P differ`,
  `/dev/null` for a missing side; with it, `GIT binary patch` and the two
  literal parts (new, then old), as before.
- Empty files pair as renames as they always did (ADR 0016), and print as
  git prints such a pair: `similarity index 100%`, `rename from`,
  `rename to`. Nothing changes on the server.

The ids are SHA-1 of `blob LEN\0` and the bytes (`patch::git_blob_id`,
`sha1dc`, already a dependency of `leep-cli`). The client hashes bytes it
holds to print the hunks. Content a block does not print is not
downloaded: an exact rename and a change of mode only need none. A file
and a link with the same bytes still are, for their delete and add. Binary
content built to collide has no id: under `--binary` its block is refused,
elsewhere it has no `index` line.

`leep diff --json --patch` adds the text as `patch`: beside the server's
`/v1/diff` answer for revisions, beside `diff` for the working copy. Only
when asked, since the text downloads every changed file and a revision's
JSON otherwise downloads none.

`leep apply` reads every form it read before, `renamed:` and `mode change`
included, so patches written by older clients still apply. `--stat` is
unchanged. The MCP `leep_diff` tool, which wrote its own `diff --leep`
headers, prints through the same writer (`leep_cli::commands::diff::
pending`, then `fmt::git_block`), so its blocks are those of `leep diff
FROM TO` with the same rename setting. It keeps its limits, 1 MiB a side
and 256 KiB an answer, and reads at most 16 MiB in one call, judged from
the listed sizes before any download; a file left out or a block cut is
said on a line starting `[leep_diff:`, which no patch line can start
with, and a first such line says the patch is not complete.

## Consequences
- `git apply` and `leep apply` take the same patch. A test makes one tree
  with every kind of change in a scratch git repository and in a working
  copy, compares `leep diff` with `git diff -M` block by block, and applies
  leep's patch with both; smaller trees do the same for carriage returns,
  quoted names, a file that becomes a folder and back, a swap of two
  names and a mode change of an empty file. git there reads no settings
  of the machine's but `core.quotePath=false` and `core.autocrlf=false`; a
  missing git skips it, except in CI. The test runs on Unix only (it makes
  symbolic links and modes, and names Windows cannot hold); on Windows
  the unit tests pinned to git's text cover the writer.
- Scripts that looked for `renamed:` or `mode change` in `leep diff`
  output must read `rename from`/`rename to` and `old mode`/`new mode`.
  This is the text of the CLI, not a `/v1` shape.
- Blocks are longer by their `diff --git` and `index` lines.

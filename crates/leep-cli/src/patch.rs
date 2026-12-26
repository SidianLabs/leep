//! Reading and applying unified diffs for `leep apply`.
//!
//! Two dialects are read, each file block in either:
//! - `leep diff`: `--- a/P` / `+++ b/P` with `/dev/null` for a missing side,
//!   `renamed: A -> B (N%)` and `mode change P: regular -> executable`
//!   lines, and with `--binary` the `new file mode` / `deleted file mode`
//!   lines and a `GIT binary patch` after its `Binary files ... differ`.
//! - git (`git diff`, `git diff --binary`, `git format-patch` mail):
//!   `diff --git` headers with `new file mode`, `deleted file mode`,
//!   `old mode` / `new mode`, `rename from` / `rename to`, `index`, and
//!   `GIT binary patch` blocks, literal or delta.
//!
//! One rule holds throughout: where a line can be read two ways (a path
//! with or without its `a/`, a part that may or may not belong to the
//! block), the patch is refused and the line named; the parser never picks.
//!
//! Text before the first file block (a diffstat, a note) is skipped; in a
//! mail everything up to the first `---` line is, so unlike `git am` a diff
//! quoted in the message is never applied. After that the patch is read
//! strictly: a stray line ends a block, and a hunk, a binary part or a git
//! header line outside one is an error. Applying never guesses: a hunk applies where its old lines match exactly, at its line
//! or the nearest other place, and otherwise becomes a conflict with both
//! versions in markers. A hunk with no old lines applies only at its line.
//!
//! The patch is untrusted input: sizes it states are charged to a
//! [`Budget`] before anything is unpacked, it never decides how much memory
//! is reserved up front, and its lines are counted against
//! [`MAX_PATCH_LINES`] before any is kept.

use std::io::Read;

use leep_core::FileKind;

use crate::error::{CliError, Result};

/// One file's change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilePatch {
    /// `None` for a new file.
    pub old_path: Option<String>,
    /// `None` for a deleted file.
    pub new_path: Option<String>,
    /// The kind the old side had, when the patch says (git modes).
    pub old_kind: Option<FileKind>,
    /// The kind the new side has, when the patch says.
    pub new_kind: Option<FileKind>,
    pub hunks: Vec<Hunk>,
    pub binary: Option<Binary>,
    /// A `Binary files ... differ` line with no content after it.
    pub binary_without_content: bool,
    /// The old side's git blob id from the block's `index <old>..<new>`
    /// line, when it is written in full (40 hex digits): a binary delta
    /// copies ranges of the file it applies to, so only this id checks the
    /// file it is applied to, as git checks it.
    pub old_blob: Option<String>,
    /// Where the block starts in the patch (1-based line), for errors.
    pub line: usize,
    /// Seen `---`/`+++` or a hunk: later headers start a new file.
    has_body: bool,
    /// The paths come from a `renamed:`, `rename from`/`to` or
    /// `mode change` line, which name them exactly: a `---`/`+++` pair
    /// in the block must agree.
    named: bool,
    /// A `diff --git X X` line without `a/` and `b/` (`--no-prefix`): the
    /// block's `---`/`+++` paths are taken as written.
    no_prefix: bool,
    /// The block has a `diff --git` line.
    git: bool,
    /// A leep `renamed:` line under 100% similar: its hunk must follow.
    partial_rename: bool,
    /// The `diff --git` line's two paths as written, and its line: where
    /// other lines name both sides, it is checked against them as a whole
    /// rather than split on its own ([`git_line_names`]).
    git_line: Option<(String, usize)>,
    /// What each line of the block says about its two sides, held until
    /// the block is read and then checked against each other
    /// ([`settle_paths`]).
    claims: Vec<Claim>,
}

/// What one line of a block says about one side (old or new) of it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Claim {
    old: bool,
    said: Said,
    line: usize,
    what: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Said {
    /// There is no file on this side (`/dev/null`, `new file mode` for the
    /// old side, `deleted file mode` for the new).
    Absent,
    /// There is a file on this side, at no path the line says (`old mode`).
    Present,
    /// There is a file on this side, at this path.
    Path(String),
    /// The `diff --git` line's name for this side: the path when there is
    /// a file there, else the other side's path (git names a new or
    /// deleted file on both sides).
    Name(String),
}

impl FilePatch {
    /// The path named in messages: the new one, else the old.
    pub fn path(&self) -> &str {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or("?")
    }

    /// A block naming these paths, for tests elsewhere.
    #[cfg(test)]
    pub fn named(old: Option<&str>, new: Option<&str>, line: usize) -> Self {
        FilePatch {
            old_path: old.map(str::to_string),
            new_path: new.map(str::to_string),
            line,
            ..FilePatch::default()
        }
    }

    pub fn is_rename(&self) -> bool {
        matches!((&self.old_path, &self.new_path), (Some(a), Some(b)) if a != b)
    }

    fn claim(&mut self, old: bool, said: Said, line: usize, what: &'static str) {
        self.claims.push(Claim {
            old,
            said,
            line,
            what,
        });
    }

    /// Claims for both sides from a pair of paths, `None` being absent.
    fn claim_pair(
        &mut self,
        old: &Option<String>,
        new: &Option<String>,
        line: usize,
        what: &'static str,
    ) {
        for (is_old, p) in [(true, old), (false, new)] {
            let said = p.clone().map_or(Said::Absent, Said::Path);
            self.claim(is_old, said, line, what);
        }
    }
}

/// The block's paths from every line that names them: refused unless they
/// all agree. A side one line calls absent and another names is a
/// contradiction, not a default, and two paths without a rename line are
/// two files, not one.
fn settle_paths(p: &mut FilePatch) -> Result<()> {
    let side = |old: bool| p.claims.iter().filter(move |c| c.old == old);
    let name = |old: bool| if old { "old" } else { "new" };
    let mut resolved: [Option<String>; 2] = [None, None];
    let mut absent = [false; 2];
    for (k, old) in [(0, true), (1, false)] {
        let mut path: Option<&Claim> = None;
        let mut gone: Option<&Claim> = None;
        let mut there: Option<&Claim> = None;
        for c in side(old) {
            match &c.said {
                Said::Absent => gone = gone.or(Some(c)),
                Said::Present => there = there.or(Some(c)),
                Said::Path(x) => match path {
                    Some(Claim {
                        said: Said::Path(y),
                        line,
                        what,
                        ..
                    }) if y != x => {
                        return Err(bad(
                            c.line,
                            format!(
                                "`{}` names the {} file {x}, but `{what}` at line {line} \
                                 names it {y}",
                                c.what,
                                name(old)
                            ),
                        ))
                    }
                    Some(_) => {}
                    None => path = Some(c),
                },
                Said::Name(_) => {}
            }
        }
        if let (Some(g), Some(t)) = (gone, path.or(there)) {
            return Err(bad(
                t.line,
                format!(
                    "`{}` says the {} side has a file, but `{}` at line {} says it has none",
                    t.what,
                    name(old),
                    g.what,
                    g.line
                ),
            ));
        }
        absent[k] = gone.is_some();
        resolved[k] = match path {
            Some(Claim {
                said: Said::Path(x),
                ..
            }) => Some(x.clone()),
            _ => None,
        };
    }
    // Where the other lines name both sides, the `diff --git` line must be
    // those two paths, with `a/` and `b/` or (`--no-prefix`) without: it is
    // checked whole, as a split of its own could read a path holding a
    // space or starting `a/` or `b/` two ways. A side with no file is
    // named after the other.
    let both = match (&resolved, absent) {
        ([Some(a), Some(b)], _) => Some((a.clone(), b.clone())),
        ([Some(a), None], [false, true]) => Some((a.clone(), a.clone())),
        ([None, Some(b)], [true, false]) => Some((b.clone(), b.clone())),
        _ => None,
    };
    if let (Some((a, b)), Some((raw, line))) = (&both, &p.git_line) {
        if !git_line_names(raw, a, b) {
            return Err(bad(
                *line,
                format!(
                    "the `diff --git` line does not name {a} and {b}, the paths the \
                     block's other lines name"
                ),
            ));
        }
        p.old_path = (!absent[0]).then(|| a.clone());
        p.new_path = (!absent[1]).then(|| b.clone());
        return check_rename(p, &resolved);
    }
    // `diff --git`'s names: a side's path, or, for a side with no file,
    // the other side's.
    for (k, old) in [(0, true), (1, false)] {
        for c in side(old) {
            let Said::Name(n) = &c.said else { continue };
            let other = &resolved[1 - k];
            let want = if absent[k] { other } else { &resolved[k] };
            match want {
                Some(w) if w != n => {
                    return Err(bad(
                        c.line,
                        format!(
                            "the `diff --git` line names the {} file {n}, but the block's \
                             other lines name {w}",
                            name(old)
                        ),
                    ))
                }
                Some(_) => {}
                None if !absent[k] => resolved[k] = Some(n.clone()),
                None => {}
            }
        }
    }
    check_rename(p, &resolved)?;
    for (k, old) in [(0, true), (1, false)] {
        if !p.claims.is_empty() && !absent[k] && resolved[k].is_none() {
            return Err(bad(
                p.line,
                format!(
                    "the block names no {} path (or names it ambiguously, as a path \
                     holding ` b/` or ` and ` does, with no `---`/`+++` lines)",
                    name(old)
                ),
            ));
        }
    }
    let [o, n] = resolved;
    if !p.claims.is_empty() {
        p.old_path = if absent[0] { None } else { o };
        p.new_path = if absent[1] { None } else { n };
    }
    Ok(())
}

/// Two paths are one file renamed only when a line says so.
fn check_rename(p: &FilePatch, resolved: &[Option<String>; 2]) -> Result<()> {
    if let [Some(a), Some(b)] = resolved {
        let renamed = p
            .claims
            .iter()
            .any(|c| matches!(c.what, "rename from" | "rename to" | "renamed:"));
        if a != b && !renamed {
            return Err(bad(
                p.line,
                format!(
                    "the block names two paths, {a} and {b}, and no rename: with prefixes \
                     other than `a/` and `b/` (such as diff.mnemonicPrefix's) give the \
                     patch with the default ones"
                ),
            ));
        }
    }
    Ok(())
}

/// Whether a `diff --git` line (after `diff --git `) is the paths `a` and
/// `b`, as git writes them: each quoted or not, with `a/` and `b/`, or
/// both without (`--no-prefix`). Every split at a space is tried, so a path
/// holding spaces, ` b/` or a leading `a/` is matched, never guessed.
fn git_line_names(raw: &str, a: &str, b: &str) -> bool {
    let fits = |x: &str, y: &str| {
        [("a/", "b/"), ("", "")]
            .iter()
            .any(|(pa, pb)| x.strip_prefix(pa) == Some(a) && y.strip_prefix(pb) == Some(b))
    };
    let read = |half: &str| unquote(half).ok();
    if let Some((x, y)) = split_quoted(raw) {
        if let (Some(x), Some(y)) = (read(x), read(y)) {
            if fits(&x, &y) {
                return true;
            }
        }
    }
    raw.match_indices(' ').any(|(i, _)| {
        let (x, y) = (&raw[..i], &raw[i + 1..]);
        // An unquoted half is taken as written; a quoted one must be whole.
        let x = if x.starts_with('"') {
            if whole_quoted(x) {
                read(x)
            } else {
                None
            }
        } else {
            Some(x.to_string())
        };
        let y = if y.starts_with('"') {
            if whole_quoted(y) {
                read(y)
            } else {
                None
            }
        } else {
            Some(y.to_string())
        };
        matches!((x, y), (Some(x), Some(y)) if fits(&x, &y))
    })
}

/// A text hunk. Lines keep their line ending, so a last line without one
/// (`\ No newline at end of file`) compares and writes exactly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    /// 1-based line of the old side where the hunk starts (0: empty file).
    pub old_start: usize,
    pub old: Vec<String>,
    pub new: Vec<String>,
}

/// A `GIT binary patch`: the forward change, and the reverse one when the
/// patch has it (it gives the old content, to check the file on disk).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binary {
    pub forward: BinaryHunk,
    pub reverse: Option<BinaryHunk>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BinaryHunk {
    /// The whole content.
    Literal(Vec<u8>),
    /// A git delta against the other side.
    Delta(Vec<u8>),
}

/// The kind of a git mode. Any other mode (a submodule link `160000`, a
/// directory, odd permission bits) is refused rather than turned into a
/// regular file.
fn kind_of_mode(mode: &str, line: usize, path: &str) -> Result<FileKind> {
    match mode.trim() {
        "100644" => Ok(FileKind::Regular),
        "100755" => Ok(FileKind::Executable),
        "120000" => Ok(FileKind::Symlink),
        m => Err(bad(
            line,
            format!("{path}: mode {m} is not one Leep keeps (100644, 100755 or 120000)"),
        )),
    }
}

/// git's mode for a kind, as `leep diff --binary` writes it.
pub fn mode_of_kind(k: FileKind) -> &'static str {
    match k {
        FileKind::Regular => "100644",
        FileKind::Executable => "100755",
        FileKind::Symlink => "120000",
    }
}

fn kind_of_name(name: &str) -> Option<FileKind> {
    match name.trim() {
        "regular" => Some(FileKind::Regular),
        "executable" => Some(FileKind::Executable),
        "symlink" => Some(FileKind::Symlink),
        _ => None,
    }
}

/// The default of `leep apply --max-binary-mib`.
pub const DEFAULT_MAX_BINARY_MIB: usize = 256;

/// How much binary content one patch may unpack in all: inflated blocks and
/// delta results. A patch is untrusted input, and a few MB of zlib can
/// claim gigabytes, so every size it states is charged here before any
/// memory is used for it.
#[derive(Clone, Debug)]
pub struct Budget {
    left: usize,
    limit: usize,
    exceeded: bool,
}

impl Budget {
    pub fn mib(mib: usize) -> Self {
        let limit = mib.saturating_mul(1 << 20);
        Budget {
            left: limit,
            limit,
            exceeded: false,
        }
    }

    /// Charge `n` bytes, or say the limit is passed.
    pub fn take(&mut self, n: usize) -> std::result::Result<(), String> {
        if n > self.left {
            self.exceeded = true;
            return Err(format!(
                "the patch unpacks more than {} MiB of binary content \
                 (raise it with --max-binary-mib)",
                self.limit >> 20
            ));
        }
        self.left -= n;
        Ok(())
    }

    /// Whether a charge was refused: the whole apply stops, whatever the
    /// caller made of the error.
    pub fn exceeded(&self) -> bool {
        self.exceeded
    }

    pub fn limit_mib(&self) -> usize {
        self.limit >> 20
    }
}

impl Default for Budget {
    fn default() -> Self {
        Budget::mib(DEFAULT_MAX_BINARY_MIB)
    }
}

/// The first line of a `git format-patch` mail, whole: `From <40 hex>`
/// and the fixed date git writes there, so an ordinary line that starts
/// with `From ` and a hash cannot start a mail.
fn is_mail_start(line: &str) -> bool {
    line.strip_prefix("From ")
        .and_then(|r| r.split_once(' '))
        .is_some_and(|(sha, date)| {
            sha.len() == 40
                && sha.bytes().all(|b| b.is_ascii_hexdigit())
                && date == "Mon Sep 17 00:00:00 2001"
        })
}

/// `rest` split into its two paths at `sep` (` b/` of `a/X b/Y`, ` and `
/// of `A and B`): where `sep` occurs once, or, if more often, where the two
/// halves name the same path (`a/X b/X`). `None` when that does not settle
/// it.
fn split_paths<'a>(rest: &'a str, sep: &str, a: &str, b: &str) -> Option<(&'a str, &'a str)> {
    if rest.matches(sep).count() == 1 {
        return rest.split_once(sep);
    }
    // `a/X<sep>b/X`: both halves the same length once their prefixes go.
    let total = rest.len().checked_sub(sep.len() + a.len() + b.len())?;
    if total % 2 != 0 {
        return None;
    }
    let half = a.len() + total / 2;
    let (left, right) = (rest.get(..half)?, rest.get(half..)?);
    let right = right.strip_prefix(sep)?;
    let same = left.strip_prefix(a)? == right.strip_prefix(b)?;
    same.then_some((left, right))
}

/// The two paths of a `diff --git` line when the first is quoted: the
/// quoted one up to its closing `"`, and the rest after one space.
fn split_quoted(rest: &str) -> Option<(&str, &str)> {
    let b = rest.as_bytes();
    if b.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => break,
            _ => i += 1,
        }
    }
    let (a, after) = (rest.get(..=i)?, rest.get(i + 1..)?);
    Some((a, after.strip_prefix(' ')?))
}

/// Whether `s` is one quoted path and nothing more: its closing `"` is its
/// last byte, and it unquotes.
fn whole_quoted(s: &str) -> bool {
    let b = s.as_bytes();
    if b.first() != Some(&b'"') {
        return false;
    }
    let mut i = 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => break,
            _ => i += 1,
        }
    }
    i + 1 == b.len() && unquote(s).is_ok()
}

/// The two paths of a `diff --git` line when only the second is quoted
/// (git quotes each path on its own): split before the ` "` whose rest is
/// one whole quoted path. Only one can be: a later ` "` would be an
/// unescaped quote inside the earlier rest.
fn split_second_quoted(rest: &str) -> Option<(&str, &str)> {
    if rest.starts_with('"') || !rest.ends_with('"') {
        return None;
    }
    rest.match_indices(" \"")
        .map(|(i, _)| (&rest[..i], &rest[i + 1..]))
        .find(|(_, b)| whole_quoted(b))
}

/// The `A and B` of a `Binary files A and B differ` line.
fn binary_files(line: &str) -> Option<&str> {
    line.strip_prefix("Binary files ")?.strip_suffix(" differ")
}

/// Most lines a patch may have: on top of the text itself (up to
/// `--max-patch-mib`), the slices and hunk lines kept take about a gigabyte
/// at most.
pub const MAX_PATCH_LINES: usize = 8_000_000;

/// git's extended header lines; the first six change what a block names.
const GIT_HEADERS: [&str; 10] = [
    "new file mode ",
    "deleted file mode ",
    "old mode ",
    "new mode ",
    "rename from ",
    "rename to ",
    "copy from ",
    "copy to ",
    "similarity index ",
    "dissimilarity index ",
];

fn bad(line: usize, what: impl std::fmt::Display) -> CliError {
    CliError::user(format!("patch line {line}: {what}"))
}

/// A `---`/`+++` path: `None` for `/dev/null`, else without its `a/` or
/// `b/` and anything after a tab (a timestamp); a quoted git path is
/// unquoted.
pub fn header_path(raw: &str, prefix: &str) -> std::result::Result<Option<String>, String> {
    let raw = raw.split('\t').next().unwrap_or(raw).trim_end_matches('\r');
    if raw == "/dev/null" {
        return Ok(None);
    }
    let raw = unquote(raw)?;
    Ok(Some(
        raw.strip_prefix(prefix).map(str::to_string).unwrap_or(raw),
    ))
}

/// git quotes a path with unusual bytes in C style. An escape git does
/// not write is refused, not passed through as a different path.
fn unquote(s: &str) -> std::result::Result<String, String> {
    let Some(rest) = s.strip_prefix('"') else {
        return Ok(s.to_string());
    };
    let Some(inner) = rest.strip_suffix('"').filter(|_| !rest.is_empty()) else {
        return Err("a quoted path without its closing `\"`".to_string());
    };
    let mut out = Vec::new();
    let b = inner.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 1;
            match b[i] {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'a' => out.push(7),
                b'b' => out.push(8),
                b'f' => out.push(12),
                b'r' => out.push(b'\r'),
                b'v' => out.push(11),
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b'0'..=b'3'
                    if b.get(i + 1).is_some_and(|c| (b'0'..=b'7').contains(c))
                        && b.get(i + 2).is_some_and(|c| (b'0'..=b'7').contains(c)) =>
                {
                    out.push((b[i] - b'0') * 64 + (b[i + 1] - b'0') * 8 + (b[i + 2] - b'0'));
                    i += 2;
                }
                c => {
                    return Err(format!(
                        "a quoted path with an escape git does not write (`\\{}`)",
                        char::from(c).escape_default()
                    ))
                }
            }
        } else if b[i] == b'\\' {
            return Err("a quoted path that ends in `\\`".to_string());
        } else {
            out.push(b[i]);
        }
        i += 1;
    }
    String::from_utf8(out).map_err(|_| "a quoted path that is not UTF-8".to_string())
}

/// `@@ -a,b +c,d @@`: (a, b, d). A missing count is 1.
fn hunk_header(line: &str) -> Option<(usize, usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (ranges, _) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    // u32: no file has more lines, and the arithmetic on them cannot wrap.
    let num = |s: &str| s.parse::<u32>().ok().map(|n| n as usize);
    let range = |r: &str| -> Option<(usize, usize)> {
        match r.split_once(',') {
            Some((s, n)) => Some((num(s)?, num(n)?)),
            None => Some((num(r)?, 1)),
        }
    };
    let (a, b) = range(old)?;
    let (_, d) = range(new)?;
    Some((a, b, d))
}

/// Parse every file block of `text`, unpacking binary content within
/// `budget`.
///
/// In a `git format-patch` mail the patch starts after the `---` line
/// that ends the commit message, as `git am` reads it, so a message that
/// quotes a diff is not taken for one.
pub fn parse(text: &str, budget: &mut Budget) -> Result<Vec<FilePatch>> {
    // Each line costs memory beyond its bytes (its slice here, its string
    // in a hunk), so their number is bounded before any is kept.
    let count = text.bytes().filter(|&b| b == b'\n').count();
    if count > MAX_PATCH_LINES {
        return Err(CliError::user(format!(
            "the patch has {count} lines, more than the {MAX_PATCH_LINES} leep apply reads; \
             split it"
        )));
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out: Vec<FilePatch> = Vec::new();
    // Whether the last block may still take header lines.
    let mut open = false;
    // Inside a mail's headers and message, before its `---`: the line its
    // `From` was on.
    let mut in_message: Option<usize> = None;
    // A block ended by a line leep does not read, at that line: a hunk line
    // after it is a cut or edited patch, not text between patches.
    let mut ended_by_text: Option<usize> = None;
    let mut i = 0;
    let start = |out: &mut Vec<FilePatch>, line: usize| {
        out.push(FilePatch {
            line,
            ..FilePatch::default()
        });
    };
    while i < lines.len() {
        let raw = lines[i];
        let line = raw.trim_end_matches('\n').trim_end_matches('\r');
        let n = i + 1;
        if open {
            ended_by_text = None;
        }
        if is_mail_start(line) {
            ended_by_text = None;
            if let Some(from) = in_message {
                return Err(bad(
                    n,
                    format!(
                        "a mail starts before the mail at line {from} ended its message with `---`"
                    ),
                ));
            }
            in_message = Some(n);
            open = false;
            i += 1;
            continue;
        }
        if in_message.is_some() {
            if line == "---" {
                in_message = None;
            }
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("diff --git ") {
            start(&mut out, n);
            open = true;
            // A path holding ` b/` is ambiguous here unless both sides are
            // the same; `---`/`+++` or `rename` lines, when present, name
            // the paths, and a block they do not settle names none.
            out.last_mut().unwrap().git = true;
            out.last_mut().unwrap().git_line = Some((rest.to_string(), n));
            if let Some((a, b)) = split_quoted(rest) {
                // git quotes a path with a control character, `"` or `\\`;
                // the same path twice is `--no-prefix`, as below.
                let p = out.last_mut().unwrap();
                if a == b {
                    p.old_path = Some(unquote(a).map_err(|e| bad(n, e))?);
                    p.new_path = p.old_path.clone();
                    p.no_prefix = true;
                } else {
                    p.old_path = header_path(a, "a/").map_err(|e| bad(n, e))?;
                    p.new_path = header_path(b, "b/").map_err(|e| bad(n, e))?;
                }
            } else if let Some((a, b)) = split_second_quoted(rest) {
                let p = out.last_mut().unwrap();
                p.old_path = header_path(a, "a/").map_err(|e| bad(n, e))?;
                p.new_path = header_path(b, "b/").map_err(|e| bad(n, e))?;
            } else if let Some((a, _)) = split_paths(rest, " ", "", "").filter(|(a, b)| a == b) {
                // `--no-prefix`: the same path twice, as written. git with
                // prefixes never writes one path twice (`a/X b/X`), so this
                // is checked first: `b/x b/x` is the file `b/x`.
                let p = out.last_mut().unwrap();
                p.old_path = Some(unquote(a).map_err(|e| bad(n, e))?);
                p.new_path = p.old_path.clone();
                p.no_prefix = true;
            } else if let Some((a, b)) = split_paths(rest, " b/", "a/", "") {
                let p = out.last_mut().unwrap();
                p.old_path = header_path(a, "a/").map_err(|e| bad(n, e))?;
                p.new_path = Some(unquote(b).map_err(|e| bad(n, e))?);
            }
            let p = out.last_mut().unwrap();
            for (old, name) in [(true, p.old_path.clone()), (false, p.new_path.clone())] {
                if let Some(name) = name {
                    p.claim(old, Said::Name(name), n, "diff --git");
                }
            }
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("renamed: ") {
            // leep: `renamed: A -> B (N%)`.
            let (body, similar) = rest.rsplit_once(" (").unwrap_or((rest, ""));
            let partial = similar.trim_end_matches(')') != "100%";
            // leep quotes a path holding ` -> `; unquoted, the arrow must be
            // the only one.
            let (a, b) = match split_quoted(body) {
                Some((a, after)) => (
                    a,
                    after
                        .strip_prefix("-> ")
                        .ok_or_else(|| bad(n, "a `renamed:` line without ` -> `"))?,
                ),
                None => body
                    .split_once(" -> ")
                    .ok_or_else(|| bad(n, "a `renamed:` line without ` -> `"))?,
            };
            if !b.starts_with('"') && b.contains(" -> ") {
                return Err(bad(
                    n,
                    "a `renamed:` line that can be split at more than one ` -> `",
                ));
            }
            let a = unquote(a).map_err(|e| bad(n, e))?;
            let b = unquote(b).map_err(|e| bad(n, e))?;
            let (a, b) = (a.as_str(), b.as_str());
            // After `leep diff --binary`'s `diff --git` line for the same
            // paths it is part of that block.
            let reuse = open
                && out.last().is_some_and(|p| {
                    !p.has_body
                        && p.hunks.is_empty()
                        && p.old_path.as_deref() == Some(a)
                        && p.new_path.as_deref() == Some(b)
                });
            if !reuse {
                start(&mut out, n);
            }
            open = true;
            let p = out.last_mut().unwrap();
            p.old_path = Some(a.to_string());
            p.new_path = Some(b.to_string());
            p.named = true;
            p.partial_rename = partial;
            p.claim(true, Said::Path(a.to_string()), n, "renamed:");
            p.claim(false, Said::Path(b.to_string()), n, "renamed:");
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("mode change ") {
            // leep: `mode change P: old -> new`.
            let (path, kinds) = rest
                .rsplit_once(": ")
                .ok_or_else(|| bad(n, "a `mode change` line without `: `"))?;
            let (o, k) = kinds
                .split_once(" -> ")
                .ok_or_else(|| bad(n, "a `mode change` line without ` -> `"))?;
            let path = unquote(path).map_err(|e| bad(n, e))?;
            let path = path.as_str();
            let reuse = open
                && out
                    .last()
                    .is_some_and(|p| !p.has_body && p.new_path.as_deref() == Some(path));
            if !reuse {
                start(&mut out, n);
                let p = out.last_mut().unwrap();
                p.old_path = Some(path.to_string());
                p.new_path = Some(path.to_string());
                p.named = true;
            }
            open = true;
            let p = out.last_mut().unwrap();
            // After `renamed:` it names the new path; on its own, both.
            if !reuse {
                p.claim(true, Said::Path(path.to_string()), n, "mode change");
            }
            p.claim(false, Said::Path(path.to_string()), n, "mode change");
            p.old_kind = kind_of_name(o);
            p.new_kind = kind_of_name(k);
            if p.new_kind.is_none() {
                return Err(bad(n, format!("unknown file kind `{k}`")));
            }
            i += 1;
            continue;
        }
        // Extended header lines belong to the open block, before its first
        // hunk or binary part: after one they would rename or retype what
        // the hunks were read for.
        let header = |prefix: &str| line.strip_prefix(prefix).filter(|_| open);
        // git writes these only after a `diff --git` line: outside a block
        // they would be dropped, and the file made with another mode or
        // under another name.
        if !open && GIT_HEADERS.iter().any(|h| line.starts_with(h)) {
            return Err(bad(
                n,
                "a git header line outside a file block: a line before it ended \
                 its block, or it has no `diff --git` line",
            ));
        }
        let late = out
            .last()
            .is_some_and(|p| !p.hunks.is_empty() || p.binary.is_some());
        if open && late && GIT_HEADERS[..6].iter().any(|h| line.starts_with(h)) {
            return Err(bad(n, "a file header line after the block's first hunk"));
        }
        if let Some(m) = header("new file mode ") {
            let p = out.last_mut().unwrap();
            p.old_path = None;
            p.new_kind = Some(kind_of_mode(m, n, p.path())?);
            p.claim(true, Said::Absent, n, "new file mode");
            p.claim(false, Said::Present, n, "new file mode");
            i += 1;
            continue;
        }
        if let Some(m) = header("deleted file mode ") {
            let p = out.last_mut().unwrap();
            p.new_path = None;
            p.old_kind = Some(kind_of_mode(m, n, p.path())?);
            p.claim(true, Said::Present, n, "deleted file mode");
            p.claim(false, Said::Absent, n, "deleted file mode");
            i += 1;
            continue;
        }
        if let Some(m) = header("old mode ") {
            let p = out.last_mut().unwrap();
            p.old_kind = Some(kind_of_mode(m, n, p.path())?);
            p.claim(true, Said::Present, n, "old mode");
            i += 1;
            continue;
        }
        if let Some(m) = header("new mode ") {
            let p = out.last_mut().unwrap();
            p.new_kind = Some(kind_of_mode(m, n, p.path())?);
            p.claim(false, Said::Present, n, "new mode");
            i += 1;
            continue;
        }
        if let Some(a) = header("rename from ") {
            let p = out.last_mut().unwrap();
            p.old_path = Some(unquote(a).map_err(|e| bad(n, e))?);
            p.named = true;
            let a = p.old_path.clone().unwrap();
            p.claim(true, Said::Path(a), n, "rename from");
            i += 1;
            continue;
        }
        if let Some(b) = header("rename to ") {
            let p = out.last_mut().unwrap();
            p.new_path = Some(unquote(b).map_err(|e| bad(n, e))?);
            p.named = true;
            let b = p.new_path.clone().unwrap();
            p.claim(false, Said::Path(b), n, "rename to");
            i += 1;
            continue;
        }
        if header("copy from ").is_some() || header("copy to ").is_some() {
            return Err(bad(
                n,
                "copies are not supported; make the patch without copy detection",
            ));
        }
        if let Some(ids) = header("index ") {
            let old = ids.split("..").next().unwrap_or("");
            if old.len() == 40 && old.bytes().all(|b| b.is_ascii_hexdigit()) {
                if let Some(p) = out.last_mut() {
                    p.old_blob = Some(old.to_ascii_lowercase());
                }
            }
            i += 1;
            continue;
        }
        if header("similarity index ").is_some() || header("dissimilarity index ").is_some() {
            i += 1;
            continue;
        }
        if line.starts_with("--- ") && lines.get(i + 1).is_some_and(|l| l.starts_with("+++ ")) {
            let next = lines[i + 1].trim_end_matches('\n');
            let mut reuse = open && out.last().is_some_and(|p| !p.has_body);
            let mut old = header_path(&line[4..], "").map_err(|e| bad(n, e))?;
            let mut new = header_path(&next[4..], "").map_err(|e| bad(n + 1, e))?;
            // leep's own `renamed: ... (100%)` or `mode change` lines with
            // no hunk after them (a pure rename, a mode flip) are followed
            // by the next file's `---`: other paths, read with or without
            // the prefixes, start a block. After `diff --git`, or a rename
            // that changes content, they are an error.
            if let Some(p) = out
                .last()
                .filter(|p| reuse && p.named && !p.git && !p.partial_rename)
            {
                let fits = |said: &Option<String>, named: &Option<String>, pre: &str| {
                    said.is_none()
                        || said == named
                        || said.as_deref().and_then(|s| s.strip_prefix(pre)) == named.as_deref()
                };
                if !(fits(&old, &p.old_path, "a/") && fits(&new, &p.new_path, "b/")) {
                    reuse = false;
                }
            }
            // `a/` and `b/` are dropped only as a pair (or beside
            // `/dev/null`): a `--no-prefix` patch of a directory named `a`
            // keeps its paths.
            let prefixed = match (&old, &new) {
                (Some(o), Some(nw)) => o.starts_with("a/") && nw.starts_with("b/"),
                (None, Some(nw)) => nw.starts_with("b/"),
                (Some(o), None) => o.starts_with("a/"),
                (None, None) => false,
            };
            let no_prefix = reuse && out.last().is_some_and(|p| p.no_prefix);
            // Paths the block already names (`rename from`/`to`, or
            // `renamed:`) settle which reading is meant.
            let named = out
                .last()
                .filter(|p| reuse && p.named)
                .map(|p| (p.old_path.clone(), p.new_path.clone()));
            let mut settled = false;
            if let Some((o, nw)) = &named {
                let fits =
                    |said: &Option<String>, named: &Option<String>| said.is_none() || said == named;
                let so = old
                    .as_deref()
                    .map(|x| x.strip_prefix("a/").unwrap_or(x).to_string());
                let sn = new
                    .as_deref()
                    .map(|x| x.strip_prefix("b/").unwrap_or(x).to_string());
                if fits(&old, o) && fits(&new, nw) {
                    settled = true;
                } else if fits(&so, o) && fits(&sn, nw) {
                    (old, new) = (so, sn);
                    settled = true;
                }
            }
            if !settled && !no_prefix {
                if prefixed {
                    old = old.map(|o| o[2..].to_string());
                    new = new.map(|nw| nw[2..].to_string());
                } else if old.as_deref().is_some_and(|o| o.starts_with("a/"))
                    || new.as_deref().is_some_and(|nw| nw.starts_with("b/"))
                {
                    // `--- a/x` / `+++ x`, or `--- a/x` / `+++ a/x` with no
                    // `diff --git` line: with and without the prefix are
                    // both readings.
                    return Err(bad(
                        n,
                        "the `---`/`+++` paths can be read with or without an `a/` or \
                         `b/` prefix: give `a/` on `---` and `b/` on `+++`, or a \
                         `diff --git` line",
                    ));
                } else if reuse && out.last().is_some_and(|p| p.git) {
                    // git writes `a/` and `b/` unless told otherwise; a
                    // block that is not `--no-prefix` and has neither uses
                    // other prefixes, which are not read as such.
                    return Err(bad(
                        n,
                        "the `---`/`+++` paths have no `a/` or `b/` prefix and the \
                         `diff --git` line is not `--no-prefix`: give the patch with \
                         the default prefixes",
                    ));
                }
            }
            if !reuse {
                start(&mut out, n);
            }
            let p = out.last_mut().unwrap();
            // `/dev/null` on a side is how a new or deleted file is said.
            let agrees =
                |said: &Option<String>, named: &Option<String>| said.is_none() || said == named;
            if reuse && p.named && !(agrees(&old, &p.old_path) && agrees(&new, &p.new_path)) {
                return Err(bad(
                    n,
                    format!(
                        "the `---`/`+++` lines name other paths than the header at line {}",
                        p.line
                    ),
                ));
            }
            p.claim(true, old.clone().map_or(Said::Absent, Said::Path), n, "---");
            p.claim(
                false,
                new.clone().map_or(Said::Absent, Said::Path),
                n + 1,
                "+++",
            );
            if !(reuse && p.named) {
                p.old_path = old;
                p.new_path = new;
            }
            p.has_body = true;
            open = true;
            i += 2;
            continue;
        }
        if line.starts_with("@@ -") && !open {
            return Err(bad(
                n,
                "a hunk in no file block: a line before it that is not part of a hunk \
                 ended its block, or it has no `---`/`+++` header",
            ));
        }
        if line.starts_with("@@ -") {
            let (a, b, d) = hunk_header(line).ok_or_else(|| bad(n, "a bad hunk header"))?;
            // Diff tools end their own lines with LF; a CRLF here means
            // the whole patch was converted on the way (a mail client), and
            // its lines would match nothing.
            if raw.ends_with("\r\n") {
                return Err(bad(
                    n,
                    "the patch's line endings were changed to CRLF on the way; \
                     convert them back (for example with dos2unix) and apply again",
                ));
            }
            let p = out.last_mut().unwrap();
            if p.binary.is_some() {
                return Err(bad(n, "a hunk in a block that has a `GIT binary patch`"));
            }
            p.has_body = true;
            let mut hunk = Hunk {
                old_start: a,
                old: Vec::new(),
                new: Vec::new(),
            };
            let (mut left_old, mut left_new) = (b, d);
            i += 1;
            // Which side the last line went to, for `\ No newline`.
            let mut last: (bool, bool) = (false, false);
            // The sides a `\ No newline` ended: the file ends there, so no
            // line of that side may follow (git would join the next one on).
            let mut ended: (bool, bool) = (false, false);
            while i < lines.len() && (left_old > 0 || left_new > 0) {
                let l = lines[i];
                let body = l.get(1..).unwrap_or("");
                let sides = match l.as_bytes().first() {
                    Some(b' ' | b'\n' | b'\r') => (true, true),
                    Some(b'-') => (true, false),
                    Some(b'+') => (false, true),
                    _ => (false, false),
                };
                if (sides.0 && ended.0) || (sides.1 && ended.1) {
                    return Err(bad(
                        i + 1,
                        "a hunk line after `\\ No newline at end of file` ended its side",
                    ));
                }
                match l.as_bytes().first() {
                    Some(b' ') => {
                        hunk.old.push(body.to_string());
                        hunk.new.push(body.to_string());
                        left_old = left_old.saturating_sub(1);
                        left_new = left_new.saturating_sub(1);
                        last = (true, true);
                    }
                    // A blank line in a mailed patch is an empty context line.
                    Some(b'\n') | Some(b'\r') => {
                        hunk.old.push(l.to_string());
                        hunk.new.push(l.to_string());
                        left_old = left_old.saturating_sub(1);
                        left_new = left_new.saturating_sub(1);
                        last = (true, true);
                    }
                    Some(b'-') => {
                        hunk.old.push(body.to_string());
                        left_old = left_old.saturating_sub(1);
                        last = (true, false);
                    }
                    Some(b'+') => {
                        hunk.new.push(body.to_string());
                        left_new = left_new.saturating_sub(1);
                        last = (false, true);
                    }
                    Some(b'\\') => {
                        if last == (false, false) {
                            return Err(bad(
                                i + 1,
                                "a `\\ No newline at end of file` with no hunk line before it",
                            ));
                        }
                        no_newline(&mut hunk, last);
                        ended = (ended.0 || last.0, ended.1 || last.1);
                        last = (false, false);
                    }
                    _ => return Err(bad(i + 1, format!("the hunk at line {n} ends early"))),
                }
                // The patch's last line, in a hunk, with no line ending and
                // no `\ No newline` after it: the patch was cut off.
                if !l.ends_with('\n') && !l.starts_with('\\') && i + 1 == lines.len() {
                    return Err(bad(
                        i + 1,
                        "the patch ends inside a hunk line, with no line ending and no \
                         `\\ No newline at end of file`: it may be cut off",
                    ));
                }
                i += 1;
            }
            if left_old > 0 || left_new > 0 {
                return Err(bad(n, "the hunk ends early"));
            }
            // A `\ No newline` right after the last line of the hunk.
            if lines.get(i).is_some_and(|l| l.starts_with('\\')) {
                if last == (false, false) {
                    return Err(bad(
                        i + 1,
                        "a `\\ No newline at end of file` with no hunk line before it",
                    ));
                }
                no_newline(&mut hunk, last);
                i += 1;
                if lines.get(i).is_some_and(|l| l.starts_with('\\')) {
                    return Err(bad(
                        i + 1,
                        "a `\\ No newline at end of file` with no hunk line before it",
                    ));
                }
            }
            // More hunk lines than the header counts: the patch was cut or
            // edited by hand, and applying part of a hunk would be wrong.
            if let Some(l) = lines.get(i) {
                let t = l.trim_end_matches(['\n', '\r']);
                let next_file = t.starts_with("--- ")
                    && lines.get(i + 1).is_some_and(|l| l.starts_with("+++ "));
                let signature = t == "--" || t == "-- ";
                if t.starts_with(['+', '-', ' ']) && !next_file && !signature {
                    return Err(bad(
                        i + 1,
                        format!("the hunk at line {n} has more lines than its header counts"),
                    ));
                }
            }
            p.hunks.push(hunk);
            continue;
        }
        // A block with no content yet (headers, `---`/`+++`) takes it.
        let header_only = open
            && out.last().is_some_and(|p| {
                p.hunks.is_empty() && p.binary.is_none() && !p.binary_without_content
            });
        let binary_line = binary_files(line);
        if let (Some(body), true) = (binary_line, header_only) {
            let p = out.last_mut().unwrap();
            p.has_body = true;
            p.binary_without_content = true;
            // leep's form names the paths here; take them when none are set.
            if p.old_path.is_none() && p.new_path.is_none() {
                if let Some((a, b)) = split_paths(body, " and ", "a/", "b/") {
                    p.old_path = header_path(a, "a/").map_err(|e| bad(n, e))?;
                    p.new_path = header_path(b, "b/").map_err(|e| bad(n, e))?;
                    let (o, nw) = (p.old_path.clone(), p.new_path.clone());
                    p.claim_pair(&o, &nw, n, "Binary files");
                }
            }
            i += 1;
            continue;
        }
        if let Some(body) = binary_line {
            // leep without a `---` header first.
            start(&mut out, n);
            open = true;
            let p = out.last_mut().unwrap();
            if let Some((a, b)) = split_paths(body, " and ", "a/", "b/") {
                p.old_path = header_path(a, "a/").map_err(|e| bad(n, e))?;
                p.new_path = header_path(b, "b/").map_err(|e| bad(n, e))?;
                let (o, nw) = (p.old_path.clone(), p.new_path.clone());
                p.claim_pair(&o, &nw, n, "Binary files");
            }
            p.has_body = true;
            p.binary_without_content = true;
            i += 1;
            continue;
        }
        if line == "GIT binary patch" && !open {
            return Err(bad(
                n,
                "a `GIT binary patch` in no file block: a line before it ended its block",
            ));
        }
        if line == "GIT binary patch" {
            if out
                .last()
                .is_some_and(|p| !p.hunks.is_empty() || p.binary.is_some())
            {
                return Err(bad(
                    n,
                    "a `GIT binary patch` in a block that has hunks or another binary part",
                ));
            }
            i += 1;
            let (forward, next) = binary_hunk(&lines, i, budget)?;
            i = next;
            let block = |l: &&str| l.starts_with("literal ") || l.starts_with("delta ");
            let (reverse, next) = match lines.get(i) {
                Some(l) if block(l) => {
                    let (r, next) = binary_hunk(&lines, i, budget)?;
                    (Some(r), next)
                }
                _ => (None, i),
            };
            i = next;
            // git ends each block with one blank line. A block after more
            // blank lines, or a third block, is part of no reading.
            let after = lines[i..]
                .iter()
                .position(|l| !l.trim_end_matches(['\n', '\r']).is_empty());
            if let Some(k) = after.filter(|&k| lines.get(i + k).is_some_and(block)) {
                return Err(bad(
                    i + k + 1,
                    "a binary block after the part's forward and reverse blocks, or after \
                     a blank line too many",
                ));
            }
            let p = out.last_mut().unwrap();
            p.has_body = true;
            p.binary_without_content = false;
            p.binary = Some(Binary { forward, reverse });
            continue;
        }
        // Anything else after a block's body ends the block (mail text, a
        // `-- ` signature, the next commit's message). In its header part
        // it may be a header leep does not know, or the end of the block:
        // refused rather than guessed.
        let signature = line == "-- " || line == "--";
        if !line.is_empty() && open {
            // A mail's `-- ` signature ends the patch, after a block with
            // only a header (a pure rename) too.
            if signature {
                open = false;
            } else if out.last().is_some_and(|p| p.has_body) {
                open = false;
                ended_by_text = Some(n);
            } else {
                return Err(bad(n, "a line leep does not read in a file block's header"));
            }
        } else if signature {
            ended_by_text = None;
        } else if let Some(at) = ended_by_text.filter(|_| line.starts_with(['+', '-', '\\'])) {
            return Err(bad(
                n,
                format!(
                    "a hunk line after line {at} ended its file block; the patch may be cut \
                     or edited by hand"
                ),
            ));
        }
        i += 1;
    }
    if let Some(from) = in_message {
        return Err(bad(
            from,
            "the mail's message never ends: no `---` line before the patch",
        ));
    }
    for p in &mut out {
        settle_paths(p)?;
    }
    for p in &out {
        if p.old_path.is_none() && p.new_path.is_none() {
            return Err(bad(
                p.line,
                "a file block names no path (or names it ambiguously, as a path \
                 holding ` b/` or ` and ` does, with no `---`/`+++` lines)",
            ));
        }
        // A block that would change nothing is a patch damaged or cut on the
        // way: applying "nothing" would hide that.
        let mode_change = p.new_kind.is_some() && p.new_kind != p.old_kind;
        let changes = !p.hunks.is_empty()
            || p.binary.is_some()
            || p.binary_without_content
            || p.is_rename()
            || p.old_path.is_none()
            || p.new_path.is_none()
            || mode_change;
        if !changes {
            return Err(bad(
                p.line,
                format!(
                    "the block for {} changes nothing: no hunk, binary part, mode \
                     change or rename",
                    p.path()
                ),
            ));
        }
        check_hunk_order(p)?;
        // git writes a new or deleted file with its mode line; a `diff
        // --git` block whose `/dev/null` has none is read two ways (git
        // apply takes `/dev/null` as the path `dev/null`).
        let says = |what: &str| p.claims.iter().any(|c| c.what == what);
        if p.git && p.new_path.is_none() && !says("deleted file mode") {
            return Err(bad(
                p.line,
                format!(
                    "the block deletes {} with `/dev/null` but no `deleted file mode` line",
                    p.path()
                ),
            ));
        }
        if p.git && p.old_path.is_none() && !says("new file mode") {
            return Err(bad(
                p.line,
                format!(
                    "the block adds {} with `/dev/null` but no `new file mode` line",
                    p.path()
                ),
            ));
        }
        // git writes `old mode` and `new mode` together, and a file that
        // becomes a symbolic link (or back) as a deletion and an addition.
        for (one, other) in [("old mode", "new mode"), ("rename from", "rename to")] {
            if p.git && says(one) != says(other) {
                let (has, lacks) = if says(one) {
                    (one, other)
                } else {
                    (other, one)
                };
                return Err(bad(
                    p.line,
                    format!("the block for {} has `{has}` without `{lacks}`", p.path()),
                ));
            }
        }
        // (leep writes it in one block, with its `mode change` line and the
        // new content; that stays.)
        let link = |k: Option<FileKind>| k.map(|k| k == FileKind::Symlink);
        if p.git && says("old mode") && p.old_path.is_some() && p.new_path.is_some() {
            if let (Some(a), Some(b)) = (link(p.old_kind), link(p.new_kind)) {
                if a != b {
                    return Err(bad(
                        p.line,
                        format!(
                            "the block changes {} between a symbolic link and a file; git \
                             writes that as a deletion and an addition",
                            p.path()
                        ),
                    ));
                }
            }
        }
        // A side with no file has no lines: a deletion whose hunk writes
        // lines, or a new file whose hunk takes some away, says two things.
        let side = |old: bool| {
            p.hunks
                .iter()
                .any(|h| !(if old { &h.old } else { &h.new }).is_empty())
        };
        // The same for a binary part: the side with no file is empty.
        let empty = |h: Option<&BinaryHunk>| match h {
            None => true,
            Some(BinaryHunk::Literal(d)) => d.is_empty(),
            Some(BinaryHunk::Delta(_)) => false,
        };
        if let Some(b) = &p.binary {
            if p.new_path.is_none() && !empty(Some(&b.forward)) {
                return Err(bad(
                    p.line,
                    format!(
                        "the block deletes {}, but its binary part writes content",
                        p.path()
                    ),
                ));
            }
            if p.old_path.is_none() && !empty(b.reverse.as_ref()) {
                return Err(bad(
                    p.line,
                    format!(
                        "the block adds {}, but its binary part says it had content",
                        p.path()
                    ),
                ));
            }
        }
        if p.new_path.is_none() && side(false) {
            return Err(bad(
                p.line,
                format!(
                    "the block deletes {}, but a hunk of it writes lines",
                    p.path()
                ),
            ));
        }
        if p.old_path.is_none() && side(true) {
            return Err(bad(
                p.line,
                format!(
                    "the block adds {}, but a hunk of it takes lines away",
                    p.path()
                ),
            ));
        }
    }
    Ok(out)
}

/// Strip the line ending of the side(s) the last hunk line went to.
fn no_newline(hunk: &mut Hunk, last: (bool, bool)) {
    let strip = |v: &mut Vec<String>| {
        // Only the `\n`: a `\r` before it is the line's own last byte.
        if let Some(l) = v.last_mut() {
            if l.ends_with('\n') {
                l.pop();
            }
        }
    };
    if last.0 {
        strip(&mut hunk.old);
    }
    if last.1 {
        strip(&mut hunk.new);
    }
}

/// The git blob id of `data` (SHA-1 of `blob <len>\0` and the bytes), in
/// lowercase hex; `None` for content built to collide.
pub fn git_blob_id(data: &[u8]) -> Option<String> {
    let mut h = sha1dc::Hasher::new();
    h.update(format!("blob {}\0", data.len()).as_bytes());
    h.update(data);
    h.finalize().ok().map(|d| format!("{d:x}"))
}

/// A block's hunks must come in file order without overlapping, as diff
/// tools write them: hunks out of order would each be placed against text
/// the other already changed. None may follow a hunk whose side ends the
/// file (`\ No newline at end of file`).
fn check_hunk_order(p: &FilePatch) -> Result<()> {
    // The old lines a hunk covers, 0-based and end-exclusive; an insertion
    // (no old lines) sits after line `old_start`.
    let span = |h: &Hunk| {
        let from = if h.old.is_empty() {
            h.old_start
        } else {
            h.old_start.saturating_sub(1)
        };
        (from, from + h.old.len())
    };
    let open_end = |side: &[String]| side.last().is_some_and(|l| !l.ends_with('\n'));
    for (k, w) in p.hunks.windows(2).enumerate() {
        if open_end(&w[0].old) || open_end(&w[0].new) {
            return Err(bad(
                p.line,
                format!(
                    "the block for {} has a hunk after hunk {}, which ends the file \
                     (`\\ No newline at end of file`)",
                    p.path(),
                    k + 1
                ),
            ));
        }
        let ((_, end), (start, _)) = (span(&w[0]), span(&w[1]));
        if start < end {
            return Err(bad(
                p.line,
                format!(
                    "the block for {}: hunk {} starts at old line {}, inside or before hunk \
                     {}; hunks must come in file order without overlapping",
                    p.path(),
                    k + 2,
                    w[1].old_start,
                    k + 1
                ),
            ));
        }
    }
    Ok(())
}

/// A `literal N` or `delta N` block from line `i`: base85 lines up to a
/// blank one, zlib inside. Returns the block and the line after it.
fn binary_hunk(lines: &[&str], mut i: usize, budget: &mut Budget) -> Result<(BinaryHunk, usize)> {
    let head = lines
        .get(i)
        .map(|l| l.trim_end_matches(['\n', '\r']))
        .ok_or_else(|| bad(i + 1, "a binary patch without its `literal` line"))?;
    let (delta, size) = if let Some(n) = head.strip_prefix("literal ") {
        (false, n)
    } else if let Some(n) = head.strip_prefix("delta ") {
        (true, n)
    } else {
        return Err(bad(i + 1, "expected `literal N` or `delta N`"));
    };
    let size: usize = size.parse().map_err(|_| bad(i + 1, "a bad binary size"))?;
    budget.take(size).map_err(|e| bad(i + 1, e))?;
    let at = i + 1;
    i += 1;
    let mut packed = Vec::new();
    while let Some(l) = lines.get(i) {
        let l = l.trim_end_matches(['\n', '\r']);
        i += 1;
        if l.is_empty() {
            break;
        }
        packed.extend(base85_line(l).map_err(|e| bad(i, e))?);
    }
    // Never more than the header's size and one byte: enough to tell the
    // stream is longer than it says, without inflating the rest.
    let mut data = Vec::new();
    flate2::read::ZlibDecoder::new(&packed[..])
        .take(size as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|e| bad(at, format!("binary data does not inflate: {e}")))?;
    if data.len() > size {
        return Err(bad(
            at,
            format!("binary data is longer than the {size} bytes its header says"),
        ));
    }
    if data.len() != size {
        return Err(bad(
            at,
            format!(
                "binary data is {} bytes, the header says {size}",
                data.len()
            ),
        ));
    }
    Ok((
        if delta {
            BinaryHunk::Delta(data)
        } else {
            BinaryHunk::Literal(data)
        },
        i,
    ))
}

const B85: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

/// One line of git's base85: a length letter (`A`-`Z` 1-26, `a`-`z`
/// 27-52), then five characters per four bytes.
fn base85_line(l: &str) -> std::result::Result<Vec<u8>, String> {
    let b = l.as_bytes();
    let len = match b.first() {
        Some(c @ b'A'..=b'Z') => (c - b'A' + 1) as usize,
        Some(c @ b'a'..=b'z') => (c - b'a' + 27) as usize,
        _ => return Err("a binary line without its length letter".into()),
    };
    let body = &b[1..];
    if !body.len().is_multiple_of(5) || body.len() / 5 * 4 < len {
        return Err("a binary line of the wrong length".into());
    }
    let mut out = Vec::with_capacity(body.len() / 5 * 4);
    for chunk in body.chunks(5) {
        let mut v: u64 = 0;
        for c in chunk {
            let d = B85
                .iter()
                .position(|x| x == c)
                .ok_or("a character outside base85")?;
            v = v * 85 + d as u64;
        }
        if v > u32::MAX as u64 {
            return Err("a base85 group out of range".into());
        }
        out.extend((v as u32).to_be_bytes());
    }
    out.truncate(len);
    Ok(out)
}

/// `data` as a `literal` block of a `GIT binary patch`, ending with its
/// blank line.
pub fn literal_block(data: &[u8]) -> String {
    use std::io::Write;
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(data).expect("writing to memory");
    let packed = z.finish().expect("writing to memory");
    let mut out = format!("literal {}\n", data.len());
    for chunk in packed.chunks(52) {
        let n = chunk.len();
        out.push(if n <= 26 {
            (b'A' + n as u8 - 1) as char
        } else {
            (b'a' + n as u8 - 27) as char
        });
        for group in chunk.chunks(4) {
            let mut word = [0u8; 4];
            word[..group.len()].copy_from_slice(group);
            let mut v = u32::from_be_bytes(word);
            let mut digits = [0u8; 5];
            for d in digits.iter_mut().rev() {
                *d = B85[(v % 85) as usize];
                v /= 85;
            }
            out.push_str(std::str::from_utf8(&digits).unwrap());
        }
        out.push('\n');
    }
    out.push('\n');
    out
}

fn varint(d: &[u8], at: &mut usize) -> std::result::Result<usize, String> {
    let mut v: u64 = 0;
    let mut shift = 0;
    loop {
        let b = *d.get(*at).ok_or("a delta ends inside its header")?;
        *at += 1;
        v |= ((b & 0x7f) as u64) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            return usize::try_from(v).map_err(|_| "a delta header out of range".into());
        }
        if shift > 56 {
            return Err("a delta header out of range".into());
        }
    }
}

/// Apply a git delta to `base`. Its result is charged to `budget` at the
/// size the delta states, and the delta may not write a byte past it.
pub fn apply_delta(
    base: &[u8],
    delta: &[u8],
    budget: &mut Budget,
) -> std::result::Result<Vec<u8>, String> {
    let mut at = 0;
    let src = varint(delta, &mut at)?;
    if src != base.len() {
        return Err(format!(
            "the delta is against {src} bytes, the file has {}",
            base.len()
        ));
    }
    let dst = varint(delta, &mut at)?;
    budget.take(dst)?;
    let mut out = Vec::new();
    let too_long = || format!("the delta makes more than the {dst} bytes its header says");
    while at < delta.len() {
        let op = delta[at];
        at += 1;
        if op & 0x80 != 0 {
            let mut read = |bit: u8, shift: u32| -> std::result::Result<usize, String> {
                if op & bit == 0 {
                    return Ok(0);
                }
                let b = *delta.get(at).ok_or("a delta ends inside a copy")?;
                at += 1;
                Ok((b as usize) << shift)
            };
            let off = read(0x01, 0)? | read(0x02, 8)? | read(0x04, 16)? | read(0x08, 24)?;
            let mut len = read(0x10, 0)? | read(0x20, 8)? | read(0x40, 16)?;
            if len == 0 {
                len = 0x10000;
            }
            let piece = base
                .get(off..off.checked_add(len).ok_or("a copy out of range")?)
                .ok_or("a delta copies past the end of the file")?;
            if out.len() + piece.len() > dst {
                return Err(too_long());
            }
            out.extend_from_slice(piece);
        } else if op != 0 {
            let n = op as usize;
            let piece = delta
                .get(at..at + n)
                .ok_or("a delta ends inside an insert")?;
            if out.len() + piece.len() > dst {
                return Err(too_long());
            }
            out.extend_from_slice(piece);
            at += n;
        } else {
            return Err("a delta with a zero opcode".into());
        }
    }
    if out.len() != dst {
        return Err(format!(
            "the delta made {} bytes, its header says {dst}",
            out.len()
        ));
    }
    Ok(out)
}

/// What became of one hunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    /// At its own line.
    Exact,
    /// Its old lines were found this many lines from where it said.
    Moved(i64),
    /// Not found: written between conflict markers.
    Conflict,
}

/// The marker labels `leep apply` writes.
pub const WORKING: &str = "working copy";
pub const PATCH_BEFORE: &str = "patch (before)";
pub const PATCH_AFTER: &str = "patch (after)";

/// The line compares placing hunks may make in all, per patch: about a
/// second of work. Many hunks that match nothing in a long file would
/// otherwise cost hunks x lines x context.
pub const MAX_COMPARES: u64 = 200_000_000;

/// What placing a patch's hunks may still spend, in line compares. Once
/// spent, a hunk is still tried at its own line, and one that is not there
/// is a conflict without looking further.
#[derive(Clone, Debug)]
pub struct Compares {
    left: u64,
    /// Compares made, for tests and the note that the budget ran out.
    pub used: u64,
}

impl Compares {
    pub fn new(limit: u64) -> Self {
        Compares {
            left: limit,
            used: 0,
        }
    }

    pub fn spent(&self) -> bool {
        self.left == 0
    }

    /// Whether `old` matches at `at`, charging each line compared; `free`
    /// matches without charging (or stopping), for the hunk's own line.
    fn matches(&mut self, lines: &[&str], old: &[String], at: usize, free: bool) -> bool {
        for (a, b) in old.iter().zip(&lines[at..]) {
            if !free {
                if self.left == 0 {
                    return false;
                }
                self.left -= 1;
            }
            self.used += 1;
            if a != b {
                return false;
            }
        }
        true
    }
}

impl Default for Compares {
    fn default() -> Self {
        Compares::new(MAX_COMPARES)
    }
}

/// Apply `hunks` to `text` (lines with their endings). A hunk applies
/// where its old lines match exactly, at its line or the nearest place
/// after the previous hunk; one that matches nowhere is written as a
/// conflict: what is there now, what the patch expected, what it wants.
/// The search is bounded by `work` ([`Compares`]).
pub fn apply_text(text: &str, hunks: &[Hunk], work: &mut Compares) -> (String, Vec<Fit>) {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::with_capacity(text.len());
    let mut fits = Vec::with_capacity(hunks.len());
    let mut cursor = 0usize;
    // How far the previous hunks moved, so the next is looked for there.
    let mut drift: i64 = 0;
    for h in hunks {
        let (want, found) = if h.old.is_empty() {
            // An insertion with no context (`diff -U0`) has nothing to be
            // found by: it goes after line `old_start`, as unified diffs
            // number it, moved only as far as the hunks before it moved,
            // and is a conflict when that line is not there.
            let at = h.old_start as i64 + drift;
            let fits = at >= cursor as i64 && at <= lines.len() as i64;
            let want = (at.max(cursor as i64) as usize).min(lines.len());
            (want, fits.then_some(want))
        } else {
            let want = (h.old_start.max(1) as i64 - 1 + drift).max(cursor as i64) as usize;
            (want, find(&lines, &h.old, cursor, want, work))
        };
        // A new side that ends with no newline ends the file: placed before
        // other lines it would join the next one onto its last.
        let ends_file = h.new.last().is_some_and(|l| !l.ends_with('\n'));
        let found = found.filter(|at| !ends_file || at + h.old.len() == lines.len());
        match found {
            Some(at) => {
                for l in &lines[cursor..at] {
                    out.push_str(l);
                }
                for l in &h.new {
                    out.push_str(l);
                }
                let moved = at as i64 - want as i64;
                drift += moved;
                fits.push(if moved == 0 {
                    Fit::Exact
                } else {
                    Fit::Moved(moved)
                });
                cursor = at + h.old.len();
            }
            None => {
                // Where most of its old lines are: what the file holds now
                // in the place the patch meant.
                let at =
                    closest(&lines, &h.old, cursor, want, work).unwrap_or(want.min(lines.len()));
                for l in &lines[cursor..at] {
                    out.push_str(l);
                }
                let end = (at + h.old.len()).min(lines.len());
                let section =
                    |out: &mut String, marker: &str, body: &mut dyn Iterator<Item = &str>| {
                        out.push_str(marker);
                        out.push('\n');
                        for l in body {
                            out.push_str(l);
                            if !l.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                    };
                section(
                    &mut out,
                    &format!("<<<<<<< {WORKING}"),
                    &mut lines[at..end].iter().copied(),
                );
                section(
                    &mut out,
                    &format!("||||||| {PATCH_BEFORE}"),
                    &mut h.old.iter().map(String::as_str),
                );
                section(&mut out, "=======", &mut h.new.iter().map(String::as_str));
                out.push_str(&format!(">>>>>>> {PATCH_AFTER}\n"));
                fits.push(Fit::Conflict);
                cursor = end;
            }
        }
    }
    for l in &lines[cursor..] {
        out.push_str(l);
    }
    (out, fits)
}

/// The place at or after `from` where the most of `old`'s lines match in
/// line (at least one), the nearest to `want` among equals; `None` once
/// `work` is spent.
fn closest(
    lines: &[&str],
    old: &[String],
    from: usize,
    want: usize,
    work: &mut Compares,
) -> Option<usize> {
    let last = lines.len().checked_sub(old.len().max(1))?;
    let mut best: Option<(usize, usize, usize)> = None; // (score, distance, at)
    for at in from..=last {
        let cost = old.len().min(lines.len() - at) as u64;
        if work.left < cost {
            work.left = 0;
            return None;
        }
        work.left -= cost;
        work.used += cost;
        let score = old.iter().zip(&lines[at..]).filter(|(a, b)| a == b).count();
        let dist = at.abs_diff(want);
        if score > 0 && best.is_none_or(|(s, d, _)| score > s || (score == s && dist < d)) {
            best = Some((score, dist, at));
        }
    }
    best.map(|(_, _, at)| at)
}

/// Where `old` (not empty) matches at or after `from`: at `want`, its own
/// line, or else at the one other place it matches. A hunk whose text is
/// at more than one other place could be meant for any of them, so none
/// is taken (a conflict), as when it is nowhere or `work` is spent.
fn find(
    lines: &[&str],
    old: &[String],
    from: usize,
    want: usize,
    work: &mut Compares,
) -> Option<usize> {
    let last = lines.len().checked_sub(old.len())?;
    if from > last {
        return None;
    }
    let want = want.clamp(from, last);
    if work.matches(lines, old, want, true) {
        return Some(want);
    }
    let mut found = None;
    for at in (from..=last).filter(|&a| a != want) {
        if work.spent() {
            return None;
        }
        if work.matches(lines, old, at, false) {
            if found.is_some() {
                return None;
            }
            found = Some(at);
        }
    }
    found
}

/// The whole old and new text a hunk list describes when it covers the
/// file from its first line (a new or deleted file).
pub fn whole(hunks: &[Hunk]) -> (String, String) {
    let mut old = String::new();
    let mut new = String::new();
    for h in hunks {
        old.extend(h.old.iter().map(String::as_str));
        new.extend(h.new.iter().map(String::as_str));
    }
    (old, new)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `leep diff` writes for any path, `leep apply` reads back as
    /// that path: quoted ones included.
    #[test]
    fn every_quoted_path_reads_back() {
        for p in [
            "plain.txt",
            "x\u{202e}y.txt",
            "\u{2066}a\u{2069}/\u{2028}b",
            "tab\there",
            "q\"uote\\",
            "\x07\x08\x0b\x0c\r\n\x01\x7f",
            "שלום\u{200f}/é 🙂",
        ] {
            let quoted = crate::fmt::quote_path("a/", p);
            assert_eq!(
                header_path(&quoted, "a/").unwrap().as_deref(),
                Some(p),
                "{quoted}"
            );
        }
    }

    fn parse_t(text: &str) -> Result<Vec<FilePatch>> {
        parse(text, &mut Budget::default())
    }

    fn one(text: &str) -> FilePatch {
        let mut v = parse_t(text).unwrap();
        assert_eq!(v.len(), 1, "{v:?}");
        v.remove(0)
    }

    #[test]
    fn reads_a_leep_diff_with_a_rename_and_a_mode_change() {
        let text = "renamed: a.txt -> b.txt (80%)\n--- a/a.txt\n+++ b/b.txt\n@@ -1,2 +1,2 @@\n x\n-y\n+z\nmode change run.sh: regular -> executable\n";
        let v = parse_t(text).unwrap();
        assert_eq!(v.len(), 2, "{v:?}");
        assert_eq!(v[0].old_path.as_deref(), Some("a.txt"));
        assert_eq!(v[0].new_path.as_deref(), Some("b.txt"));
        assert_eq!(v[0].hunks[0].old, ["x\n", "y\n"]);
        assert_eq!(v[0].hunks[0].new, ["x\n", "z\n"]);
        assert_eq!(v[1].new_path.as_deref(), Some("run.sh"));
        assert_eq!(v[1].new_kind, Some(FileKind::Executable));
        assert!(v[1].hunks.is_empty());
    }

    #[test]
    fn a_mode_change_joins_the_diff_of_its_file() {
        let v = parse_t(
            "mode change s: regular -> executable\n--- a/s\n+++ b/s\n@@ -1 +1 @@\n-a\n+b\n",
        )
        .unwrap();
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].new_kind, Some(FileKind::Executable));
        assert_eq!(v[0].hunks.len(), 1);
    }

    #[test]
    fn a_mode_change_or_rename_alone_ends_before_the_next_files_diff() {
        // As `leep diff` writes them: a mode flip, a pure rename, then
        // another file's hunk.
        let text = "mode change b/y: regular -> executable\nrenamed: p -> q (100%)\n--- a/back\n+++ b/back\n@@ -1 +1 @@\n-a\n+b\n";
        let v = parse_t(text).unwrap();
        assert_eq!(v.len(), 3, "{v:?}");
        assert_eq!(v[0].new_path.as_deref(), Some("b/y"));
        assert!(v[0].hunks.is_empty());
        assert_eq!(v[1].old_path.as_deref(), Some("p"));
        assert_eq!(v[1].new_path.as_deref(), Some("q"));
        assert!(v[1].hunks.is_empty());
        assert_eq!(v[2].new_path.as_deref(), Some("back"));
        assert_eq!(v[2].hunks.len(), 1);
        // After `diff --git` other paths are still an error.
        let git = "diff --git a/s b/s\nold mode 100644\nnew mode 100755\n--- a/t\n+++ b/t\n@@ -1 +1 @@\n-a\n+b\n";
        assert!(parse_t(git).is_err());
    }

    #[test]
    fn reads_a_git_mail_with_new_deleted_and_renamed_files() {
        let text = "From abc Mon Sep 17 00:00:00 2001\nSubject: [PATCH] x\n\nwhy\n---\n a | 2 +-\n 1 file changed\n\n\
diff --git a/new.sh b/new.sh\nnew file mode 100755\nindex 0000000..e69de29\n--- /dev/null\n+++ b/new.sh\n@@ -0,0 +1 @@\n+echo\n\
diff --git a/old b/old\ndeleted file mode 100644\nindex 1..0\n--- a/old\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n\
diff --git a/x y b/z\nsimilarity index 100%\nrename from x y\nrename to z\n-- \n2.40.0\n";
        let v = parse_t(text).unwrap();
        assert_eq!(v.len(), 3, "{v:?}");
        assert_eq!(
            (v[0].old_path.as_deref(), v[0].new_path.as_deref()),
            (None, Some("new.sh"))
        );
        assert_eq!(v[0].new_kind, Some(FileKind::Executable));
        assert_eq!(
            (v[1].old_path.as_deref(), v[1].new_path.as_deref()),
            (Some("old"), None)
        );
        assert_eq!(
            (v[2].old_path.as_deref(), v[2].new_path.as_deref()),
            (Some("x y"), Some("z"))
        );
        assert!(v[2].is_rename() && v[2].hunks.is_empty());
    }

    #[test]
    fn no_newline_at_end_strips_the_right_side() {
        let p = one("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+a\n");
        assert_eq!(p.hunks[0].old, ["a"]);
        assert_eq!(p.hunks[0].new, ["a\n"]);
        let (t, fits) = apply_text("a", &p.hunks, &mut Compares::default());
        assert_eq!((t.as_str(), fits), ("a\n", vec![Fit::Exact]));
    }

    #[test]
    fn a_carriage_return_before_a_missing_newline_is_kept() {
        // `leep diff` of a file ending `x\r` with no newline.
        let p = one("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+x\r\n\\ No newline at end of file\n");
        assert_eq!(p.hunks[0].new, ["x\r"]);
        let (t, fits) = apply_text("a\n", &p.hunks, &mut Compares::default());
        assert_eq!((t.as_str(), fits), ("x\r", vec![Fit::Exact]));
        // On the old side it matches the file as it is.
        let p = one("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-x\r\n\\ No newline at end of file\n+y\n");
        assert_eq!(p.hunks[0].old, ["x\r"]);
        let (t, fits) = apply_text("x\r", &p.hunks, &mut Compares::default());
        assert_eq!((t.as_str(), fits), ("y\n", vec![Fit::Exact]));
    }

    #[test]
    fn no_line_of_a_side_follows_its_no_newline_marker() {
        // The marker ends the new side; ` c` after it would be joined on.
        let e =
            err("--- a/f\n+++ b/f\n@@ -1,2 +1,3 @@\n a\n+x\n\\ No newline at end of file\n c\n");
        assert!(
            e.contains("after `\\ No newline at end of file` ended its side"),
            "{e}"
        );
        // A line of the other side may follow, as git writes a last line
        // changed from no newline to one.
        let p = one("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+a\n");
        assert_eq!(p.hunks[0].old, ["a"]);
        // A marker with no line before it, or twice.
        let e = err("--- a/f\n+++ b/f\n@@ -1 +1 @@\n\\ No newline at end of file\n-a\n+b\n");
        assert!(e.contains("with no hunk line before it"), "{e}");
        let e = err("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n\\ No newline at end of file\n\\ No newline at end of file\n");
        assert!(e.contains("with no hunk line before it"), "{e}");
        // Nor may a hunk follow one that ends the file.
        let e = err("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n\\ No newline at end of file\n@@ -3 +3 @@\n-c\n+d\n");
        assert!(e.contains("which ends the file"), "{e}");
    }

    #[test]
    fn a_new_side_with_no_newline_fits_only_at_the_end_of_the_file() {
        let p = one("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+x\n\\ No newline at end of file\n");
        // Not at the end: `x` would join `c` (git writes `xc`).
        let (t, fits) = apply_text("a\nc\n", &p.hunks, &mut Compares::default());
        assert_eq!(fits, vec![Fit::Conflict]);
        assert!(!t.contains("xc"), "{t}");
        let (t, fits) = apply_text("a\n", &p.hunks, &mut Compares::default());
        assert_eq!((t.as_str(), fits), ("x", vec![Fit::Exact]));
    }

    #[test]
    fn hunks_out_of_order_or_overlapping_are_refused() {
        let e = err("--- a/f\n+++ b/f\n@@ -5 +5 @@\n-e\n+E\n@@ -1 +1 @@\n-a\n+A\n");
        assert!(e.contains("hunk 2 starts at old line 1"), "{e}");
        let e =
            err("--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n@@ -3,2 +3,2 @@\n c\n-d\n+D\n");
        assert!(e.contains("without overlapping"), "{e}");
        // Adjacent hunks, as `diff -U0` writes them, are in order.
        let p = one("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+A\n@@ -2 +2 @@\n-b\n+B\n");
        assert_eq!(p.hunks.len(), 2);
    }

    #[test]
    fn a_hunk_line_after_a_block_ended_by_text_is_refused() {
        // A hunk cut short by a line leep does not read: the rest is not
        // skipped as text between patches.
        let e = err("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\nsome text\n+c\n-d\n");
        assert!(e.contains("after line 6 ended its file block"), "{e}");
        let e =
            err("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\nsome text\n\\ No newline at end of file\n");
        assert!(e.contains("ended its file block"), "{e}");
        // A signature, a new block or a new mail ends that.
        let v = parse_t("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\nsome text\n-- \n2.43.0\n").unwrap();
        assert_eq!(v.len(), 1);
        let v = parse_t("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\nsome text\n--- a/g\n+++ b/g\n@@ -1 +1 @@\n-a\n+b\n").unwrap();
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn hunks_apply_where_they_fit_and_conflict_where_they_do_not() {
        let p = one("--- a/f\n+++ b/f\n@@ -2,2 +2,2 @@\n b\n-c\n+C\n@@ -6,1 +6,1 @@\n-f\n+F\n");
        // Two lines added on top: the first hunk moves by 2.
        let (t, fits) = apply_text(
            "0\n0\na\nb\nc\nd\ne\nx\n",
            &p.hunks,
            &mut Compares::default(),
        );
        assert_eq!(fits[0], Fit::Moved(2));
        assert_eq!(fits[1], Fit::Conflict);
        assert!(t.starts_with("0\n0\na\nb\nC\nd\ne\n"), "{t}");
        assert!(
            t.contains("<<<<<<< working copy\nx\n||||||| patch (before)\nf\n=======\nF\n>>>>>>> patch (after)\n"),
            "{t}"
        );
    }

    #[test]
    fn an_insertion_goes_after_its_line() {
        let p = one("--- a/f\n+++ b/f\n@@ -1,0 +2 @@\n+new\n");
        let (t, fits) = apply_text("a\nb\n", &p.hunks, &mut Compares::default());
        assert_eq!((t.as_str(), fits), ("a\nnew\nb\n", vec![Fit::Exact]));
    }

    #[test]
    fn base85_and_zlib_round_trip_through_a_literal_block() {
        let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        let text = format!(
            "--- a/b.bin\n+++ b/b.bin\nGIT binary patch\n{}{}",
            literal_block(&data),
            literal_block(b"old")
        );
        let p = one(&text);
        let b = p.binary.unwrap();
        assert_eq!(b.forward, BinaryHunk::Literal(data));
        assert_eq!(b.reverse, Some(BinaryHunk::Literal(b"old".to_vec())));
    }

    #[test]
    fn a_git_delta_copies_and_inserts() {
        // src 5, dst 7: copy 0..3 ("abc"), insert "XY", copy 3..5 ("de").
        let delta = [5u8, 7, 0x91, 0, 3, 2, b'X', b'Y', 0x91, 3, 2];
        assert_eq!(
            apply_delta(b"abcde", &delta, &mut Budget::default()).unwrap(),
            b"abcXYde"
        );
        assert!(apply_delta(b"abcd", &delta, &mut Budget::default()).is_err());
    }

    #[test]
    fn a_binary_change_without_content_is_marked() {
        let p = one("--- a/i.png\n+++ b/i.png\nBinary files a/i.png and b/i.png differ\n");
        assert!(p.binary_without_content);
        let p = one("Binary files /dev/null and b/i.png differ\n");
        assert_eq!((p.old_path, p.new_path.as_deref()), (None, Some("i.png")));
    }

    #[test]
    fn a_binary_line_after_a_text_file_starts_its_own_block() {
        let v = parse_t("--- a/t\n+++ b/t\n@@ -1 +1 @@\n-a\n+b\nBinary files a/i and b/i differ\n")
            .unwrap();
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(!v[0].binary_without_content);
        assert!(v[1].binary_without_content && v[1].path() == "i");
    }

    #[test]
    fn a_short_hunk_is_an_error() {
        assert!(parse_t("--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n a\n").is_err());
    }

    /// zlib of `n` zero bytes, as base85 lines.
    fn packed_zeros(n: usize) -> String {
        let block = literal_block(&vec![0u8; n]);
        block.split_once('\n').unwrap().1.to_string()
    }

    #[test]
    fn an_inflate_bomb_stops_at_its_stated_size() {
        // 8 MiB of zeros packs into a few KB; the header claims 10 bytes.
        let text = format!(
            "--- a/b\n+++ b/b\nGIT binary patch\nliteral 10\n{}",
            packed_zeros(8 << 20)
        );
        let e = parse_t(&text).unwrap_err().to_string();
        assert!(e.contains("longer than the 10 bytes"), "{e}");
    }

    #[test]
    fn a_stated_size_past_the_budget_is_refused_before_inflating() {
        for size in ["18446744073709551615", "268435457"] {
            let text = format!(
                "--- a/b\n+++ b/b\nGIT binary patch\nliteral {size}\n{}",
                packed_zeros(4)
            );
            let e = parse_t(&text).unwrap_err().to_string();
            assert!(e.contains("--max-binary-mib"), "{e}");
        }
        let text = format!(
            "--- a/b\n+++ b/b\nGIT binary patch\nliteral 3000000\n{}",
            packed_zeros(3_000_000)
        );
        let e = parse(&text, &mut Budget::mib(2)).unwrap_err().to_string();
        assert!(e.contains("more than 2 MiB"), "{e}");
        assert!(parse(&text, &mut Budget::mib(3)).is_ok());
    }

    #[test]
    fn a_delta_may_not_write_past_its_stated_size() {
        // src 4, dst 4, then copies of the whole base, again and again.
        let mut delta = vec![4u8, 4];
        for _ in 0..1000 {
            delta.extend([0x91, 0, 4]);
        }
        let e = apply_delta(b"abcd", &delta, &mut Budget::default()).unwrap_err();
        assert!(e.contains("more than the 4 bytes"), "{e}");
        // A huge stated size is charged before anything is made.
        let mut huge = vec![4u8];
        huge.extend([0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]);
        let e = apply_delta(b"abcd", &huge, &mut Budget::default()).unwrap_err();
        assert!(e.contains("--max-binary-mib"), "{e}");
    }

    #[test]
    fn malformed_deltas_are_errors() {
        let b = &mut Budget::default();
        for delta in [
            &[4u8, 4, 0x91, 2, 4][..],                // copy past the end
            &[4, 4, 0x9f, 0xff, 0xff, 0xff, 0xff, 1], // offset far out
            &[4, 4, 0x91, 0],                         // ends inside a copy
            &[4, 4, 5, b'a'],                         // ends inside an insert
            &[4, 4, 0],                               // zero opcode
            &[4],                                     // no dst size
            &[4, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 1], // varint
            &[4, 2, 1, b'x'],                         // short of its size
        ] {
            assert!(apply_delta(b"abcd", delta, b).is_err(), "{delta:?}");
        }
    }

    #[test]
    fn quoted_paths_are_read_and_odd_ones_do_not_panic() {
        let p = one("--- \"a/sp\\303\\251cial \\\"q\\\"\"\n+++ \"b/sp\\303\\251cial \\\"q\\\"\"\n@@ -1 +1 @@\n-a\n+b\n");
        assert_eq!(p.new_path.as_deref(), Some("spécial \"q\""));
        for odd in ["\"a/\\1x€\"", "\"a/\\", "\"a/\\7\"", "\"\\777\"", "\"€\\"] {
            let _ = parse_t(&format!("--- {odd}\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n"));
        }
    }

    #[test]
    fn a_binary_files_line_without_paths_does_not_panic() {
        assert!(parse_t("Binary files differ\n").unwrap().is_empty());
        let _ = parse_t("--- a/x\n+++ b/x\nBinary files differ\n");
    }

    #[test]
    fn an_insertion_without_context_applies_only_at_its_line() {
        let p = one("--- a/f\n+++ b/f\n@@ -100,0 +101 @@\n+x\n");
        let (t, fits) = apply_text("a\nb\nc\n", &p.hunks, &mut Compares::default());
        assert_eq!(fits, [Fit::Conflict]);
        assert!(t.starts_with("a\nb\nc\n<<<<<<< working copy\n"), "{t}");
        let p = one("--- a/f\n+++ b/f\n@@ -3,0 +4 @@\n+x\n");
        let (t, fits) = apply_text("a\nb\nc\n", &p.hunks, &mut Compares::default());
        assert_eq!((t.as_str(), fits), ("a\nb\nc\nx\n", vec![Fit::Exact]));
        // -U0: a change moved by one line carries the insertion after it.
        let p = one("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+A\n@@ -2,0 +3 @@\n+x\n");
        let (t, fits) = apply_text("0\na\nb\nc\n", &p.hunks, &mut Compares::default());
        assert_eq!(fits, [Fit::Moved(1), Fit::Exact]);
        assert_eq!(t, "0\nA\nb\nx\nc\n");
    }

    #[test]
    fn a_hunk_longer_than_its_header_is_an_error() {
        let e = parse_t("--- a/f\n+++ b/f\n@@ -1,1 +1,1 @@\n-a\n+b\n-c\n+d\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("more lines than its header counts"), "{e}");
        // The next file's header and a mail signature are not hunk lines.
        let v = parse_t("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n--- a/g\n+++ b/g\n@@ -1 +1 @@\n-c\n+d\n-- \n2.40\n").unwrap();
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn a_mail_that_quotes_a_diff_in_its_message_applies_only_its_patch() {
        let text = "From 0123456789abcdef0123456789abcdef01234567 Mon Sep 17 00:00:00 2001\n\
From: A <a@example.com>\nSubject: [PATCH] fix\n\nThe old code did this:\n\n\
diff --git a/evil b/evil\n--- a/evil\n+++ b/evil\n@@ -1 +1 @@\n-x\n+y\n\n\
---\n f | 2 +-\n 1 file changed\n\n\
diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n-- \n2.40.0\n\n\
From 1123456789abcdef0123456789abcdef01234567 Mon Sep 17 00:00:00 2001\n\
Subject: [PATCH 2/2] more\n\n--- a/q\n+++ b/q\n@@ -1 +1 @@\n-q\n+r\n---\n\
diff --git a/g b/g\n--- a/g\n+++ b/g\n@@ -1 +1 @@\n-c\n+d\n";
        let v = parse_t(text).unwrap();
        let paths: Vec<&str> = v.iter().map(FilePatch::path).collect();
        assert_eq!(paths, ["f", "g"]);
    }

    #[test]
    fn modes_leep_does_not_keep_are_refused() {
        for (header, mode) in [
            ("new file mode 160000", "160000"),
            ("old mode 100644\nnew mode 104755", "104755"),
            ("deleted file mode 040000", "040000"),
            ("new file mode 100664", "100664"),
        ] {
            let e = parse_t(&format!("diff --git a/sub b/sub\n{header}\n"))
                .unwrap_err()
                .to_string();
            assert!(e.contains("sub: mode") && e.contains(mode), "{e}");
        }
    }

    #[test]
    fn a_patch_converted_to_crlf_on_the_way_is_refused() {
        let e = parse_t("--- a/f\r\n+++ b/f\r\n@@ -1 +1 @@\r\n-a\r\n+b\r\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("CRLF"), "{e}");
        // CRLF inside the lines of a CRLF file is content.
        let p = one("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\r\n+b\r\n");
        assert_eq!(p.hunks[0].new, ["b\r\n"]);
    }

    #[test]
    fn hunk_numbers_past_u32_are_refused() {
        assert!(parse_t("--- a/f\n+++ b/f\n@@ -9223372036854775808 +1 @@\n-a\n+b\n").is_err());
    }

    #[test]
    fn a_hunk_after_a_stray_line_is_an_error_not_dropped() {
        let e = parse_t("--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\njunk\n@@ -5 +5 @@\n-e\n+E\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("line 7") && e.contains("no file block"), "{e}");
        // Before the first hunk: the block would change nothing.
        let e = parse_t("--- a/f\n+++ b/f\njunk\n@@ -1 +1 @@\n-a\n+b\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("line 1") || e.contains("line 4"), "{e}");
        // A hunk before any block.
        let e = parse_t("note\n@@ -1 +1 @@\n-a\n+b\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("line 2"), "{e}");
    }

    #[test]
    fn a_block_that_changes_nothing_is_an_error() {
        let e = parse_t("--- a/f\n+++ b/f\n").unwrap_err().to_string();
        assert!(e.contains("line 1") && e.contains("changes nothing"), "{e}");
        let e = parse_t("diff --git a/f b/f\nindex 1..2 100644\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("changes nothing"), "{e}");
        // New and deleted empty files, renames and mode changes do change
        // something.
        for ok in [
            "diff --git a/n b/n\nnew file mode 100644\nindex 0..e69\n",
            "diff --git a/n b/n\ndeleted file mode 100644\nindex e69..0\n",
            "--- /dev/null\n+++ b/n\n",
            "diff --git a/x b/y\nsimilarity index 100%\nrename from x\nrename to y\n",
            "diff --git a/s b/s\nold mode 100644\nnew mode 100755\n",
            "mode change s: regular -> executable\n",
        ] {
            assert!(parse_t(ok).is_ok(), "{ok}");
        }
    }

    const MAIL: &str = "From 0123456789abcdef0123456789abcdef01234567 Mon Sep 17 00:00:00 2001\n";

    #[test]
    fn a_mail_that_never_ends_its_message_is_an_error() {
        let e = parse_t(&format!(
            "{MAIL}Subject: x\n\nwhy\ndiff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("line 1") && e.contains("---"), "{e}");
        // The next mail starts while the first is still in its message.
        let e = parse_t(&format!(
            "{MAIL}Subject: x\n\nwhy\n{MAIL}Subject: y\n\nz\n---\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("line 1") && e.contains("line 5"), "{e}");
    }

    #[test]
    fn only_a_whole_mail_from_line_starts_a_mail() {
        let text = "From 0123456789abcdef0123456789abcdef01234567 is what broke\n\
--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(one(text).path(), "f");
    }

    #[test]
    fn small_header_mistakes_are_errors() {
        // A malformed escape in a quoted path.
        let e = parse_t("--- \"a/\\1x\"\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("escape"), "{e}");
        // A header line after the block's first hunk.
        let e = parse_t("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\nrename to g\n")
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("line 7") && e.contains("after the block's first hunk"),
            "{e}"
        );
        // ` b/` in a path: settled when both sides are the same, refused
        // when nothing settles it, read from `---`/`+++` when present.
        let p = one("diff --git a/x b/y b/x b/y\nnew file mode 100644\n");
        assert_eq!(p.new_path.as_deref(), Some("x b/y"));
        let e = parse_t("diff --git a/x b/y b/z\nnew file mode 100644\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("ambiguously"), "{e}");
        // Read from `---`/`+++`, which name two paths and no rename.
        let e = err("diff --git a/x b/y b/z\n--- a/x b/y\n+++ b/z\n@@ -1 +1 @@\n-a\n+b\n");
        assert!(e.contains("no rename"), "{e}");
        let p = one("diff --git a/x b/y b/z\nrename from x b/y\nrename to z\n\
             --- a/x b/y\n+++ b/z\n@@ -1 +1 @@\n-a\n+b\n");
        assert_eq!(
            (p.old_path.as_deref(), p.new_path.as_deref()),
            (Some("x b/y"), Some("z"))
        );
    }

    #[test]
    fn a_block_holds_hunks_or_one_binary_part_never_both() {
        let bin = literal_block(b"new");
        // Hunks, then a binary part in the same block.
        let e = parse_t(&format!(
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\nGIT binary patch\n{bin}"
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("has hunks or another binary part"), "{e}");
        // A binary part, then a hunk.
        let e = parse_t(&format!(
            "diff --git a/f b/f\nGIT binary patch\n{bin}@@ -1 +1 @@\n-a\n+b\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("has a `GIT binary patch`"), "{e}");
        // Two binary parts.
        let e = parse_t(&format!(
            "diff --git a/f b/f\nGIT binary patch\n{bin}GIT binary patch\n{bin}"
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("another binary part"), "{e}");
        // A binary part after a stray line ended its block (a block ends
        // at a stray line once it has a body).
        let e = parse_t(&format!(
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\nstray\nGIT binary patch\n{bin}"
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("in no file block"), "{e}");
    }

    #[test]
    fn git_header_lines_outside_a_block_are_errors() {
        for h in [
            "rename to g",
            "new file mode 100644",
            "similarity index 90%",
            "old mode 100644",
        ] {
            let e = parse_t(&format!(
                "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\nstray\n{h}\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(e.contains("outside a file block"), "{h}: {e}");
        }
    }

    #[test]
    fn a_patch_past_the_line_cap_is_refused_before_it_is_split() {
        let text = "\n".repeat(MAX_PATCH_LINES + 1);
        let e = parse_t(&text).unwrap_err().to_string();
        assert!(e.contains("more than the"), "{e}");
    }

    #[test]
    fn a_quoted_path_must_be_utf8() {
        let e = parse_t("--- \"a/\\377\"\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("not UTF-8"), "{e}");
    }

    #[test]
    fn paths_leep_diff_quotes_read_back() {
        for path in ["tab\there", "nl\nx", "q\"uote", "back\\slash", "plain/é"] {
            let text = crate::fmt::git_block(
                path,
                path,
                Some((b"a\n", FileKind::Regular)),
                Some((b"b\n", FileKind::Regular)),
                None,
                false,
            )
            .unwrap();
            assert_eq!(one(&text).new_path.as_deref(), Some(path), "{text}");
            let a = crate::fmt::quote_path("a/", path);
            let b = crate::fmt::quote_path("b/", path);
            let p = one(&format!(
                "diff --git {a} {b}\n--- {a}\n+++ {b}\n@@ -1 +1 @@\n-a\n+b\n"
            ));
            assert_eq!(
                (p.old_path.as_deref(), p.new_path.as_deref()),
                (Some(path), Some(path)),
                "{a}"
            );
        }
    }

    #[test]
    fn a_diff_git_line_with_only_its_second_path_quoted_splits() {
        let both = |p: &FilePatch| (p.old_path.clone(), p.new_path.clone());
        let p = one(
            "diff --git a/b/a/x \"b/back\\\\slash\"\nsimilarity index 100%\n\
             rename from b/a/x\nrename to \"back\\\\slash\"\n",
        );
        assert_eq!(both(&p), (Some("b/a/x".into()), Some("back\\slash".into())));
        let p = one("diff --git a/p q \"b/r\\ts\"\nrename from p q\nrename to \"r\\ts\"\n");
        assert_eq!(both(&p), (Some("p q".into()), Some("r\ts".into())));
        // A ` "` inside the first path is not where it splits.
        let p = one("diff --git a/u \"v \"b/w\"\nrename from u \"v\nrename to w\n");
        assert_eq!(both(&p), (Some("u \"v".into()), Some("w".into())));
        assert!(!whole_quoted("\"x\" \"y\""));
        assert!(!whole_quoted("\"x\\q\""));
    }

    #[test]
    fn a_no_prefix_patch_keeps_its_paths() {
        let both = |p: &FilePatch| (p.old_path.clone(), p.new_path.clone());
        let p = one("diff --git a/x a/x\n--- a/x\n+++ a/x\n@@ -1 +1 @@\n-a\n+b\n");
        assert_eq!(both(&p), (Some("a/x".into()), Some("a/x".into())));
        let p = one("diff --git b/y b/y\n--- b/y\n+++ b/y\n@@ -1 +1 @@\n-a\n+b\n");
        assert_eq!(both(&p), (Some("b/y".into()), Some("b/y".into())));
        // Without a `diff --git` line, `--- a/x` / `+++ a/x` reads as `a/x`
        // or as `x` with prefixes: refused.
        let e = parse_t("--- a/x\n+++ a/x\n@@ -1 +1 @@\n-a\n+b\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("with or without"), "{e}");
        let p = one("diff --git f f\n--- f\n+++ f\n@@ -1 +1 @@\n-a\n+b\n");
        assert_eq!(p.new_path.as_deref(), Some("f"));
        // Without a `diff --git` line, a/ and b/ come off as a pair.
        let p = one("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n");
        assert_eq!(p.new_path.as_deref(), Some("x"));
    }

    fn err(text: &str) -> String {
        parse_t(text).unwrap_err().to_string()
    }

    #[test]
    fn a_no_prefix_block_under_a_directory_named_b_is_not_a_rename() {
        let both = |p: &FilePatch| (p.old_path.clone(), p.new_path.clone());
        let bin = literal_block(b"new");
        let p = one(&format!("diff --git b/x b/x\nGIT binary patch\n{bin}"));
        assert_eq!(both(&p), (Some("b/x".into()), Some("b/x".into())));
        assert!(!p.is_rename());
        let p = one("diff --git b/run b/run\nold mode 100644\nnew mode 100755\n");
        assert_eq!(both(&p), (Some("b/run".into()), Some("b/run".into())));
        let p = one(
            "diff --git b/a/x b/a/x\nnew file mode 100644\n--- /dev/null\n+++ b/a/x\n@@ -0,0 +1 @@\n+a\n",
        );
        assert_eq!(both(&p), (None, Some("b/a/x".into())));
        let p = one("diff --git \"b/t\\tx\" \"b/t\\tx\"\nold mode 100644\nnew mode 100755\n");
        assert_eq!(p.new_path.as_deref(), Some("b/t\tx"));
        assert!(!p.is_rename());
    }

    #[test]
    fn a_binary_part_has_at_most_two_blocks_one_blank_line_apart() {
        let (new, old) = (literal_block(b"new"), literal_block(b"old"));
        let e = err(&format!(
            "diff --git a/f b/f\nGIT binary patch\n{new}\n{old}"
        ));
        assert!(e.contains("a blank line too many"), "{e}");
        let e = err(&format!(
            "diff --git a/f b/f\nGIT binary patch\n{new}{old}{old}"
        ));
        assert!(e.contains("forward and reverse"), "{e}");
        let p = one(&format!(
            "diff --git a/f b/f\nGIT binary patch\n{new}{old}\n"
        ));
        assert!(p.binary.unwrap().reverse.is_some());
    }

    #[test]
    fn a_line_leep_does_not_read_in_a_block_header_is_an_error() {
        let e = err("diff --git a/x b/x\nstray\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n");
        assert!(e.contains("line 2") && e.contains("does not read"), "{e}");
    }

    #[test]
    fn a_cut_last_hunk_line_is_an_error() {
        let e = err("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+bc");
        assert!(e.contains("cut off"), "{e}");
        let p = one("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+bc\n\\ No newline at end of file");
        assert_eq!(p.hunks[0].new, ["bc"]);
    }

    #[test]
    fn header_paths_with_and_without_a_prefix_are_refused() {
        for (o, n) in [("a/x", "x"), ("x", "b/x"), ("a/x", "a/x"), ("b/x", "b/x")] {
            let e = err(&format!("--- {o}\n+++ {n}\n@@ -1 +1 @@\n-a\n+b\n"));
            assert!(e.contains("with or without"), "{o} {n}: {e}");
        }
        let p = one("--- x\n+++ x\n@@ -1 +1 @@\n-a\n+b\n");
        assert_eq!(p.new_path.as_deref(), Some("x"));
        // `rename from`/`to` settle it: a `--no-prefix` rename out of `a/`.
        let p = one(
            "diff --git a/x z\nsimilarity index 90%\nrename from a/x\nrename to z\n--- a/x\n+++ z\n@@ -1 +1 @@\n-a\n+b\n",
        );
        assert_eq!(
            (p.old_path.as_deref(), p.new_path.as_deref()),
            (Some("a/x"), Some("z"))
        );
    }

    #[test]
    fn renamed_lines_read_back_one_way() {
        let line = crate::fmt::rename_line("x -> y", "z", 90);
        assert_eq!(line, "renamed: \"x -> y\" -> \"z\" (90%)");
        let p = one(&format!("{line}\n"));
        assert_eq!(
            (p.old_path.as_deref(), p.new_path.as_deref()),
            (Some("x -> y"), Some("z"))
        );
        let p = one(&format!("{}\n", crate::fmt::rename_line("a", "b", 100)));
        assert_eq!(p.new_path.as_deref(), Some("b"));
        let e = err("renamed: x -> y -> z (90%)\n");
        assert!(e.contains("more than one"), "{e}");
        // A rename whose paths hold ` b/`, as `leep diff --binary` writes it.
        let p = one("diff --git \"a/p b/q\" \"b/r b/s\"\nrenamed: p b/q -> r b/s (100%)\n");
        assert_eq!(
            (p.old_path.as_deref(), p.new_path.as_deref()),
            (Some("p b/q"), Some("r b/s"))
        );
    }

    #[test]
    fn a_header_line_that_says_something_before_the_first_block_is_refused() {
        for h in [
            "rename to x",
            "new mode 100644",
            "new file mode 100755",
            "similarity index 9%",
        ] {
            let e = err(&format!("{h}\n--- /dev/null\n+++ b/f\n@@ -0,0 +1 @@\n+b\n"));
            assert!(e.contains("outside a file block"), "{h}: {e}");
        }
        // An `index` line there says nothing and is skipped.
        let p = one("index 1..2\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n");
        assert_eq!(p.new_path.as_deref(), Some("f"));
    }

    #[test]
    fn header_lines_that_contradict_each_other_are_refused() {
        let cases = [
            // A deletion whose `+++` names the file.
            (
                "diff --git a/x b/x\ndeleted file mode 100644\n--- a/x\n+++ b/x\n@@ -1 +0,0 @@\n-a\n",
                "says it has none",
            ),
            // A new file whose `---` names it.
            (
                "diff --git a/x b/x\nnew file mode 100644\n--- a/x\n+++ b/x\n@@ -0,0 +1 @@\n+a\n",
                "says it has none",
            ),
            // A rename whose `---` or `+++` is /dev/null.
            (
                "diff --git a/a b/x\nrename from a\nrename to x\n--- /dev/null\n+++ b/x\n@@ -0,0 +1 @@\n+a\n",
                "says it has none",
            ),
            (
                "diff --git a/a b/x\nrename from a\nrename to x\n--- a/a\n+++ /dev/null\n@@ -1 +0,0 @@\n-a\n",
                "says it has none",
            ),
            // `new file mode` after `rename from`.
            (
                "diff --git a/a b/x\nrename from a\nrename to x\nnew file mode 100644\n",
                "says it has none",
            ),
            // `old mode` on a new file.
            (
                "diff --git a/x b/x\nnew file mode 100644\nold mode 100644\n",
                "says it has none",
            ),
            // Two names for one side.
            (
                "diff --git a/x b/y\nrename from z\nrename to y\n",
                "does not name z and y",
            ),
            (
                "diff --git a/a b/x\nrename from a\nrename to x\n--- a/a\n+++ b/y\n@@ -1 +1 @@\n-a\n+b\n",
                "other paths",
            ),
            // Two paths and no rename.
            ("--- old/x\n+++ new/x\n@@ -1 +1 @@\n-a\n+b\n", "no rename"),
            ("diff --git a/x b/y\nold mode 100644\nnew mode 100755\n", "no rename"),
            // Other prefixes (diff.mnemonicPrefix).
            (
                "diff --git i/x w/x\n--- i/x\n+++ w/x\n@@ -1 +1 @@\n-a\n+b\n",
                "default prefixes",
            ),
            (
                "diff --git i/x w/x\nnew file mode 100644\n--- /dev/null\n+++ w/x\n@@ -0,0 +1 @@\n+a\n",
                "default prefixes",
            ),
        ];
        for (text, want) in cases {
            let e = err(text);
            assert!(e.contains(want), "{text}: {e}");
        }
        // A side with no file has no lines.
        let e = err("diff --git a/x b/x\ndeleted file mode 100644\n--- a/x\n+++ /dev/null\n@@ -1 +1 @@\n-a\n+b\n");
        assert!(
            e.contains("deletes x, but a hunk of it writes lines"),
            "{e}"
        );
        let e = err("diff --git a/x b/x\nnew file mode 100644\n--- /dev/null\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n");
        assert!(
            e.contains("adds x, but a hunk of it takes lines away"),
            "{e}"
        );
        // git's pairs and its way of writing a type change.
        let e = err("diff --git a/x b/x\nnew mode 120000\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n");
        assert!(e.contains("`new mode` without `old mode`"), "{e}");
        let e = err("diff --git a/f b/f\nrename from f\ndeleted file mode 100644\n--- a/f\n+++ /dev/null\n@@ -1 +0,0 @@\n-a\n");
        assert!(e.contains("`rename from` without `rename to`"), "{e}");
        let e = err("diff --git a/x b/x\nold mode 100644\nnew mode 120000\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n");
        assert!(e.contains("between a symbolic link and a file"), "{e}");
        // leep's own form of it reads.
        let p = one("diff --git a/x b/x\nmode change x: symlink -> regular\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-t\n\\ No newline at end of file\n+b\n");
        assert_eq!(p.new_kind, Some(FileKind::Regular));
        // A deleted binary file's forward part is empty, a new one's
        // reverse part too.
        let deleted = format!(
            "diff --git a/x b/x\ndeleted file mode 100644\nGIT binary patch\n{}{}",
            literal_block(b"new"),
            literal_block(b"old")
        );
        let e = err(&deleted);
        assert!(
            e.contains("deletes x, but its binary part writes content"),
            "{e}"
        );
        let added = format!(
            "diff --git a/x b/x\nnew file mode 100644\nGIT binary patch\n{}{}",
            literal_block(b"new"),
            literal_block(b"old")
        );
        let e = err(&added);
        assert!(
            e.contains("adds x, but its binary part says it had content"),
            "{e}"
        );
        let ok = format!(
            "diff --git a/x b/x\ndeleted file mode 100644\nGIT binary patch\n{}{}",
            literal_block(b""),
            literal_block(b"old")
        );
        assert_eq!(one(&ok).new_path, None);
        // In a git block, `/dev/null` comes with its mode line.
        let e = err("diff --git a/x b/x\n--- a/x\n+++ /dev/null\n@@ -1 +0,0 @@\n-a\n");
        assert!(e.contains("no `deleted file mode` line"), "{e}");
        let e = err("diff --git a/x b/x\n--- /dev/null\n+++ b/x\n@@ -0,0 +1 @@\n+a\n");
        assert!(e.contains("no `new file mode` line"), "{e}");
        // A `--no-prefix` rename: the `diff --git` line is the two paths
        // as the rename lines name them, though it splits two ways.
        let p = one("diff --git x a/x\nsimilarity index 100%\nrename from x\nrename to a/x\n");
        assert_eq!(
            (p.old_path.as_deref(), p.new_path.as_deref()),
            (Some("x"), Some("a/x"))
        );
        let p = one("diff --git dir/s p s p\nrename from dir/s p\nrename to s p\n--- dir/s p\t\n+++ s p\t\n@@ -1 +1 @@\n-a\n+b\n");
        assert_eq!(
            (p.old_path.as_deref(), p.new_path.as_deref()),
            (Some("dir/s p"), Some("s p"))
        );
        let p = one("diff --git \"\\303\\251\" b/y\nrename from \"\\303\\251\"\nrename to b/y\n");
        assert_eq!(
            (p.old_path.as_deref(), p.new_path.as_deref()),
            (Some("é"), Some("b/y"))
        );
        assert!(git_line_names("a/x b/y", "x", "y") && git_line_names("x y", "x", "y"));
        assert!(!git_line_names("i/x w/y", "x", "y") && !git_line_names("a/x y", "x", "y"));
        // What git writes for each still reads.
        let both = |p: &FilePatch| (p.old_path.clone(), p.new_path.clone());
        let p = one("diff --git a/x b/x\ndeleted file mode 100644\n--- a/x\n+++ /dev/null\n@@ -1 +0,0 @@\n-a\n");
        assert_eq!(both(&p), (Some("x".into()), None));
        let p = one("diff --git a/x b/x\nnew file mode 100644\nindex 0000000..e69de29\n");
        assert_eq!(both(&p), (None, Some("x".into())));
        let p = one("diff --git a/a b/x\nsimilarity index 90%\nrename from a\nrename to x\n--- a/a\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n");
        assert_eq!(both(&p), (Some("a".into()), Some("x".into())));
        let p =
            one("diff --git x x\nnew file mode 100644\n--- /dev/null\n+++ x\n@@ -0,0 +1 @@\n+a\n");
        assert_eq!(both(&p), (None, Some("x".into())));
    }

    #[test]
    fn a_hunk_whose_text_is_in_more_than_one_other_place_is_a_conflict() {
        let h = |start: usize| Hunk {
            old_start: start,
            old: vec!["x\n".into()],
            new: vec!["X\n".into()],
        };
        let mut work = Compares::default();
        // At its own line: taken, though the text is elsewhere too.
        let (t, fits) = apply_text("x\nq\nx\n", &[h(3)], &mut work);
        assert_eq!((t.as_str(), fits), ("x\nq\nX\n", vec![Fit::Exact]));
        // Not at its own line, and at two other places: either is a guess.
        let (_, fits) = apply_text("x\nq\nx\n", &[h(2)], &mut work);
        assert_eq!(fits, [Fit::Conflict]);
        // At one other place: moved there.
        let (t, fits) = apply_text("q\nq\nx\n", &[h(1)], &mut work);
        assert_eq!((t.as_str(), fits), ("q\nq\nX\n", vec![Fit::Moved(2)]));
    }

    #[test]
    fn a_quoted_path_needs_its_closing_quote() {
        let e = err("--- \"a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n");
        assert!(e.contains("closing"), "{e}");
    }

    #[test]
    fn placing_hunks_is_bounded_by_the_compare_budget() {
        // 2000 hunks that match nothing in a 20000-line file: about 4e7
        // compares to find and score each, unbounded.
        let text: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
        let hunks: Vec<Hunk> = (0..2_000)
            .map(|i| Hunk {
                old_start: 1 + i * 10,
                old: vec![format!("nowhere {i}\n"), "nor here\n".into()],
                new: vec!["x\n".into()],
            })
            .collect();
        let limit = 1_000_000;
        let mut work = Compares::new(limit);
        let (_, fits) = apply_text(&text, &hunks, &mut work);
        assert!(fits.iter().all(|f| *f == Fit::Conflict));
        assert!(work.spent());
        // Past the budget only each hunk's own line is tried, free.
        let own: u64 = hunks.len() as u64 * 2;
        assert!(work.used <= limit + own, "{} compares", work.used);
        // Hunks at their own line still apply once it is spent.
        let mut spent = Compares::new(0);
        let at_line = [Hunk {
            old_start: 3,
            old: vec!["line 2\n".into()],
            new: vec!["two\n".into()],
        }];
        let (t, fits) = apply_text(&text, &at_line, &mut spent);
        assert_eq!(fits, [Fit::Exact]);
        assert!(t.starts_with("line 0\nline 1\ntwo\nline 3\n"));
        // Moved hunks are found while it lasts.
        let moved = [Hunk {
            old_start: 1,
            old: vec!["line 5\n".into()],
            new: vec!["five\n".into()],
        }];
        let (_, fits) = apply_text(&text, &moved, &mut Compares::default());
        assert_eq!(fits, [Fit::Moved(5)]);
    }

    /// Truncations and byte changes of valid patches: the parser and the
    /// appliers may refuse them, never panic.
    #[test]
    fn damaged_patches_never_panic() {
        let seeds = [
            "renamed: a.txt -> b.txt (80%)\n--- a/a.txt\n+++ b/b.txt\n@@ -1,2 +1,2 @@\n x\n-y\n+z\nmode change run.sh: regular -> executable\n".to_string(),
            "diff --git a/n b/n\nnew file mode 100755\n--- /dev/null\n+++ b/n\n@@ -0,0 +1,2 @@\n+a\n+b\n\\ No newline at end of file\ndiff --git \"a/q\\303\\251\" \"b/q\\303\\251\"\nrename from \"q\\303\\251\"\nrename to z\n".to_string(),
            format!(
                "diff --git a/b.bin b/b.bin\n--- a/b.bin\n+++ b/b.bin\nGIT binary patch\n{}{}Binary files a/x and b/x differ\n",
                literal_block(b"\0\x01new"),
                literal_block(b"old")
            ),
            "From 0123456789abcdef0123456789abcdef01234567 Mon\nSubject: x\n\nmsg\n---\n f | 1\n\n--- a/f\n+++ b/f\n@@ -2,3 +2,0 @@\n-a\n-b\n-c\n@@ -9,0 +7 @@\n+d\n-- \n".to_string(),
        ];
        let base = "x\ny\na\nb\nc\nd\ne\nf\ng\nh\n";
        let try_one = |bytes: &[u8]| {
            let text = String::from_utf8_lossy(bytes);
            if let Ok(v) = parse_t(&text) {
                for p in v {
                    let _ = apply_text(base, &p.hunks, &mut Compares::default());
                    let _ = apply_text("", &p.hunks, &mut Compares::default());
                    if let Some(b) = &p.binary {
                        for h in std::iter::once(&b.forward).chain(&b.reverse) {
                            if let BinaryHunk::Delta(d) = h {
                                let _ = apply_delta(b"old", d, &mut Budget::default());
                            }
                        }
                    }
                }
            }
        };
        let mut rng: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for seed in &seeds {
            let b = seed.as_bytes();
            for cut in 0..=b.len() {
                try_one(&b[..cut]);
                try_one(&b[cut..]);
            }
            for _ in 0..3000 {
                let mut m = b.to_vec();
                for _ in 0..1 + next() % 3 {
                    let at = (next() as usize) % m.len();
                    m[at] = match next() % 6 {
                        0 => b'\n',
                        1 => b'\\',
                        2 => b'"',
                        3 => b'0' + (next() % 10) as u8,
                        4 => m[at] ^ 0x80,
                        _ => next() as u8,
                    };
                }
                try_one(&m);
            }
        }
        // Random deltas against a small base.
        for _ in 0..20000 {
            let n = (next() % 24) as usize;
            let mut d = vec![3u8];
            d.extend((0..n).map(|_| next() as u8));
            let _ = apply_delta(b"old", &d, &mut Budget::mib(1));
        }
    }
}

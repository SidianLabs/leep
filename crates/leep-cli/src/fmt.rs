//! Human-readable rendering helpers: dates, short ids and file diffs.

use leep_core::FileKind;
use serde::Serialize;
use similar::TextDiff;

pub fn short(id: impl std::fmt::Display) -> String {
    id.to_string().chars().take(12).collect()
}

/// Text someone else wrote (a CI summary, a changeset title), made safe to
/// print on one line: control characters, the bidirectional and line
/// separator controls and the invisible characters ([`is_invisible`]) are
/// shown escaped (`\n`, `\u{1b}`, `\u{202e}`, `\u{200b}`), so the text
/// cannot start a line of its own, reorder what follows, drive the
/// terminal or pass for another name. Everything else prints as written, accents and emoji
/// included. A backslash is kept too, so a literal `\n` typed in the text
/// reads the same as an escaped newline: harmless, as neither breaks the line.
pub fn one_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() || is_bidi_or_separator(c) || is_invisible(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Characters with no visible form of their own, which would let a name or
/// a line look like another: the zero width space, the word joiner and
/// invisible operators, the byte order mark and the tag characters. ZWNJ
/// and ZWJ are not among them; scripts and emoji need them.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{200b}' | '\u{2060}'..='\u{2064}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}'
    )
}

/// A file name read from disk, made safe to print on one line as
/// [`one_line`] makes text: bytes that are not UTF-8 are written `\xNN`.
/// A backslash is not escaped, so a name spelled with a literal `\xff`
/// prints as the byte 0xff does: print only, never a key.
pub fn os_name(name: &std::ffi::OsStr) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut out = String::new();
        for chunk in name.as_bytes().utf8_chunks() {
            out.push_str(&one_line(chunk.valid()));
            for b in chunk.invalid() {
                out.push_str(&format!("\\x{b:02x}"));
            }
        }
        out
    }
    #[cfg(not(unix))]
    {
        // Windows names are UTF-16: unpaired surrogates are written
        // `\u{XXXX}`, one by one.
        use std::os::windows::ffi::OsStrExt;
        let units: Vec<u16> = name.encode_wide().collect();
        let mut out = String::new();
        for r in char::decode_utf16(units) {
            match r {
                Ok(c) => out.push_str(&one_line(c.encode_utf8(&mut [0; 4]))),
                Err(e) => out.push_str(&format!("\\u{{{:04x}}}", e.unpaired_surrogate())),
            }
        }
        out
    }
}

/// [`one_line`] for a line of prose (a commit message), where a tab is only
/// spacing and is kept, as are the marks ordinary Hebrew and Arabic text
/// uses. [`one_line`] escapes those: it is for names, where an invisible
/// mark can make two names look alike.
pub fn prose_line(s: &str) -> String {
    escape_but(s, |c| c == '\t' || is_mark(c))
}

/// A line of a file (without its `\n`) as a person is shown it: search
/// results always, and diffs, `blame` and `cat` on a terminal or with
/// colour on (`term::for_eyes`). `first`: the file's first line, where a
/// byte order mark may stand. The one table, [`content_hidden`], is
/// shared by all of them, so they cannot drift apart.
pub fn content_line(s: &str, first: bool) -> String {
    let mut out = String::with_capacity(s.len());
    push_content_line(&mut out, s, first);
    out
}

/// [`content_line`] appended to `out`; whether any character was escaped.
pub fn push_content_line(out: &mut String, s: &str, first: bool) -> bool {
    let (body, cr) = match s.strip_suffix('\r') {
        Some(b) => (b, true),
        None => (s, false),
    };
    let mut escaped = false;
    for (i, c) in body.chars().enumerate() {
        let bom = c == '\u{feff}' && first && i == 0;
        if content_hidden(c) && !bom {
            out.extend(c.escape_default());
            escaped = true;
        } else {
            out.push(c);
        }
    }
    if cr {
        out.push('\r');
    }
    escaped
}

/// Whether a character of a file's line is shown escaped (`\u{1b}`,
/// `\r`), as `char::escape_default` writes it:
///
/// | Characters | Shown |
/// |---|---|
/// | C0 controls but tab, DEL, C1 controls (ESC, BEL, the one-byte CSI U+009B) | escaped |
/// | tab | as it is |
/// | CR right before the line's end (CRLF files) | as it is (the caller strips it) |
/// | CR anywhere else | escaped |
/// | bidirectional embeddings, overrides and isolates U+202A to U+202E, U+2066 to U+2069 | escaped |
/// | line and paragraph separators U+2028, U+2029 | escaped |
/// | zero width space U+200B, word joiner and invisible operators U+2060 to U+2064, tag characters U+E0000 to U+E007F | escaped |
/// | byte order mark U+FEFF | as it is first in a file, else escaped |
/// | the marks U+200E, U+200F, U+061C, ZWNJ U+200C, ZWJ U+200D, all other UTF-8 | as it is |
///
/// The invisible ones have no visible form of their own.
pub fn content_hidden(c: char) -> bool {
    (c.is_control() && c != '\t') || is_override(c) || is_separator(c) || is_invisible(c)
}

/// A paragraph someone wrote (a review comment, a request's message), or
/// several lines a program printed: line breaks and tabs are kept, as the
/// caller prints the lines indented under a label. Every other control
/// character is escaped, as are the line and paragraph separators and the
/// bidirectional overrides and isolates, which reorder what follows them.
/// The marks ordinary Hebrew and Arabic text uses (U+200E, U+200F,
/// U+061C) are kept.
pub fn block(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if (c.is_control() && c != '\n' && c != '\t') || is_override(c) || is_separator(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Text from the server in an error: each line made safe with
/// [`one_line`], and the lines after the first indented, so that none can
/// pass for a line of leep's own. Leep's server usually sends one line.
pub fn server_text(s: &str) -> String {
    s.lines().map(one_line).collect::<Vec<_>>().join("\n  ")
}

/// The bidirectional embeddings, overrides and isolates: U+202A to U+202E
/// and U+2066 to U+2069.
fn is_override(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The left-to-right, right-to-left and Arabic letter marks.
fn is_mark(c: char) -> bool {
    matches!(c, '\u{200e}' | '\u{200f}' | '\u{061c}')
}

fn is_separator(c: char) -> bool {
    matches!(c, '\u{2028}' | '\u{2029}')
}

fn escape_but(s: &str, keep: impl Fn(char) -> bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if !keep(c) && (c.is_control() || is_bidi_or_separator(c)) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

fn is_bidi_or_separator(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// How many discarded paths a command names on its own lines; `--json`
/// carries every one.
pub const DISCARDED_SHOWN: usize = 20;

/// One line per path a command threw away uncommitted content of, at most
/// [`DISCARDED_SHOWN`], then one line for the rest.
pub fn discarded_lines(paths: &[String]) -> Vec<String> {
    let mut out: Vec<String> = paths
        .iter()
        .take(DISCARDED_SHOWN)
        .map(|p| format!("discarded uncommitted {}", one_line(p)))
        .collect();
    if paths.len() > DISCARDED_SHOWN {
        let n = paths.len() - DISCARDED_SHOWN;
        out.push(format!(
            "discarded {n} more {} (`--json` lists every path)",
            if n == 1 { "file" } else { "files" }
        ));
    }
    out
}

/// How many paths a refusal names before it counts the rest.
pub const PATHS_SHOWN: usize = 10;

/// At most [`PATHS_SHOWN`] of `paths`, escaped and joined, then how many
/// more there are: a refusal that every command gives stays readable for a
/// write of thousands of files.
pub fn few<S: AsRef<str>>(paths: &[S]) -> String {
    let shown: Vec<String> = paths
        .iter()
        .take(PATHS_SHOWN)
        .map(|p| one_line(p.as_ref()))
        .collect();
    match paths.len().saturating_sub(shown.len()) {
        0 => shown.join(", "),
        n => format!("{} and {n} more", shown.join(", ")),
    }
}

/// `1 file`, `2 files`.
pub fn plural(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// `YYYY-MM-DD HH:MM:SS` in UTC for a unix timestamp.
pub fn utc_time(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

/// One side of a file diff: content and kind.
pub type Side<'a> = Option<(&'a [u8], FileKind)>;

/// `renamed: old -> new (97%)`, the line `leep diff` and `leep status` print
/// for a detected rename. A path holding ` -> ` is quoted, so the line
/// reads back one way.
pub fn rename_line(from: &str, to: &str, similarity: u8) -> String {
    let odd = |p: &str| p.contains(" -> ") || p.starts_with('"');
    let both = odd(from) || odd(to);
    format!(
        "renamed: {} -> {} ({similarity}%)",
        quote_if("", from, both),
        quote_if("", to, both)
    )
}

/// One file's block of a patch as `git diff` prints it (ADR 0142), so
/// `git apply` and `leep apply` both take it: `diff --git`, then git's
/// header lines (modes in octal, a rename as `similarity index` / `rename
/// from` / `rename to`, an `index` line of git blob ids when the content
/// changed), then the hunks or the binary part. A change between a file
/// and a link is a delete and an add, as git prints it. `similarity` is a
/// detected rename's (`from` differs from `to`); with `binary` binary
/// content is carried whole (`GIT binary patch`), its block's ids in full.
/// `Err` only then, for binary content whose blob id cannot be had (built
/// to collide with another); elsewhere such a block has no `index` line.
pub fn git_block(
    from: &str,
    to: &str,
    old: Side,
    new: Side,
    similarity: Option<u8>,
    binary: bool,
) -> std::result::Result<String, String> {
    let link = |s: Side| s.is_some_and(|(_, k)| k == FileKind::Symlink);
    if old.is_some() && new.is_some() && link(old) != link(new) {
        let mut out = git_block(from, from, old, None, None, binary)?;
        out.push_str(&git_block(to, to, None, new, None, binary)?);
        return Ok(out);
    }
    let mode = crate::patch::mode_of_kind;
    // A rename's paths holding ` b/` cannot be split apart unquoted.
    let split = from != to && (from.contains(" b/") || to.contains(" b/"));
    let mut out = format!(
        "diff --git {} {}\n",
        quote_if("a/", from, split),
        quote_if("b/", to, split)
    );
    match (old, new) {
        (Some((_, ok)), Some((_, nk))) if ok != nk => {
            out.push_str(&format!("old mode {}\nnew mode {}\n", mode(ok), mode(nk)));
        }
        (None, Some((_, k))) => out.push_str(&format!("new file mode {}\n", mode(k))),
        (Some((_, k)), None) => out.push_str(&format!("deleted file mode {}\n", mode(k))),
        _ => {}
    }
    if from != to {
        out.push_str(&format!(
            "similarity index {}%\nrename from {}\nrename to {}\n",
            similarity.unwrap_or(100),
            quote_path("", from),
            quote_path("", to)
        ));
    }
    let old_bytes = old.map_or(&[][..], |(d, _)| d);
    let new_bytes = new.map_or(&[][..], |(d, _)| d);
    if old.is_some() && new.is_some() && old_bytes == new_bytes {
        // An exact rename or a change of mode only: no content to show.
        return Ok(out);
    }
    let id = |s: Side| -> std::result::Result<String, String> {
        let Some((d, _)) = s else {
            return Ok("0".repeat(40));
        };
        crate::patch::git_blob_id(d).ok_or_else(|| {
            "a file's git blob id cannot be had (its content is built to collide)".to_string()
        })
    };
    let texts = (as_text(old_bytes), as_text(new_bytes));
    let is_text = texts.0.is_some() && texts.1.is_some();
    let (a_id, b_id) = match (id(old), id(new)) {
        (Ok(a), Ok(b)) => (Some(a), Some(b)),
        // git apply takes binary content only with its ids.
        (Err(e), _) | (_, Err(e)) if binary && !is_text => return Err(e),
        _ => (None, None),
    };
    if let (Some(a_id), Some(b_id)) = (a_id, b_id) {
        // In full where the block carries binary content, as `git diff
        // --binary` writes them (git apply needs them there); short
        // elsewhere, text blocks of a `--binary` patch included.
        let short = if binary && !is_text { 40 } else { 7 };
        out.push_str(&format!("index {}..{}", &a_id[..short], &b_id[..short]));
        if let (Some((_, ok)), Some((_, nk))) = (old, new) {
            if ok == nk {
                out.push_str(&format!(" {}", mode(nk)));
            }
        }
        out.push('\n');
    }
    let a = old.map_or("/dev/null".to_string(), |_| quote_path("a/", from));
    let b = new.map_or("/dev/null".to_string(), |_| quote_path("b/", to));
    match texts {
        (Some(o), Some(n)) => hunks(&mut out, &a, &b, o, n),
        _ if binary => {
            out.push_str("GIT binary patch\n");
            out.push_str(&crate::patch::literal_block(new_bytes));
            out.push_str(&crate::patch::literal_block(old_bytes));
        }
        _ => out.push_str(&format!("Binary files {a} and {b} differ\n")),
    }
    Ok(out)
}

/// The unified hunks from `o` to `n`, 3 lines of context, after a `---`
/// and `+++` pair; nothing when there is no hunk (an empty file).
fn hunks(out: &mut String, a: &str, b: &str, o: &str, n: &str) {
    let (ol, nl) = (lines(o), lines(n));
    let diff = TextDiff::configure()
        .newline_terminated(true)
        .diff_slices(&ol, &nl);
    // Written here rather than by `similar`, which takes a last line
    // ending in a bare `\r` for one that ends: it would write neither the
    // `\n` nor the `\ No newline` marker.
    let mut udiff = diff.unified_diff();
    udiff.context_radius(3);
    for (k, hunk) in udiff.iter_hunks().enumerate() {
        if k == 0 {
            // As git does, a name with a space ends in a tab, so a reader
            // cannot take its end for a timestamp.
            let tab = |n: &str| if n.contains(' ') { "\t" } else { "" };
            out.push_str(&format!("--- {a}{}\n+++ {b}{}\n", tab(a), tab(b)));
        }
        out.push_str(&format!("{}\n", hunk.header()));
        for change in hunk.iter_changes() {
            out.push(match change.tag() {
                similar::ChangeTag::Delete => '-',
                similar::ChangeTag::Insert => '+',
                similar::ChangeTag::Equal => ' ',
            });
            let line = change.value();
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
}

/// One entry of `leep log -L` as a patch block (ADR 0144) in ADR 0142's
/// format: `diff --git`, the `---` and `+++` lines (`/dev/null` where the
/// file was created), and a hunk per changed part of the range holding the
/// whole part on both sides, unchanged lines as context, as `git log -L`
/// prints it.
pub fn range_block(
    from: &str,
    to: &str,
    created: bool,
    ranges: &[leep_core::api::LineRange],
) -> String {
    let split = from != to && (from.contains(" b/") || to.contains(" b/"));
    let mut out = format!(
        "diff --git {} {}\n",
        quote_if("a/", from, split),
        quote_if("b/", to, split)
    );
    let a = if created {
        "/dev/null".to_string()
    } else {
        quote_path("a/", from)
    };
    let b = quote_path("b/", to);
    let tab = |n: &str| if n.contains(' ') { "\t" } else { "" };
    out.push_str(&format!("--- {a}{}\n+++ {b}{}\n", tab(&a), tab(&b)));
    for r in ranges {
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            r.old_start, r.old_lines, r.new_start, r.new_lines
        ));
        let o: Vec<&str> = r.old.iter().map(String::as_str).collect();
        let n: Vec<&str> = r.new.iter().map(String::as_str).collect();
        let diff = TextDiff::configure()
            .newline_terminated(true)
            .diff_slices(&o, &n);
        for change in diff.iter_all_changes() {
            out.push(match change.tag() {
                similar::ChangeTag::Delete => '-',
                similar::ChangeTag::Insert => '+',
                similar::ChangeTag::Equal => ' ',
            });
            let line = change.value();
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    out
}

/// One hunk of [`hunks`]' patch: its header's numbers, and the lines it
/// changes, 1-based.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HunkLines {
    pub old_start: usize,
    pub old_lines: usize,
    pub new_start: usize,
    pub new_lines: usize,
    /// In the patch's order: `(true, n)` removes old line `n`,
    /// `(false, n)` adds new line `n`.
    pub changed: Vec<(bool, usize)>,
}

/// The hunks the patch from `o` to `n` has, from the same line diff and
/// context as [`git_block`] writes them, so each matches its `@@` line.
pub fn hunk_lines(o: &str, n: &str) -> Vec<HunkLines> {
    let (ol, nl) = (lines(o), lines(n));
    let diff = TextDiff::configure()
        .newline_terminated(true)
        .diff_slices(&ol, &nl);
    let mut udiff = diff.unified_diff();
    udiff.context_radius(3);
    // The header's numbers as `similar` writes them: an empty side starts
    // at the line before.
    let start = |r: std::ops::Range<usize>| match r.len() {
        0 => r.start,
        _ => r.start + 1,
    };
    udiff
        .iter_hunks()
        .map(|hunk| {
            let ops = hunk.ops();
            let (first, last) = (ops[0], ops[ops.len() - 1]);
            let old = first.old_range().start..last.old_range().end;
            let new = first.new_range().start..last.new_range().end;
            let mut h = HunkLines {
                old_start: start(old.clone()),
                old_lines: old.len(),
                new_start: start(new.clone()),
                new_lines: new.len(),
                ..HunkLines::default()
            };
            for change in hunk.iter_changes() {
                match (change.tag(), change.old_index(), change.new_index()) {
                    (similar::ChangeTag::Delete, Some(i), _) => {
                        h.changed.push((true, i + 1));
                    }
                    (similar::ChangeTag::Insert, _, Some(i)) => {
                        h.changed.push((false, i + 1));
                    }
                    _ => {}
                }
            }
            h
        })
        .collect()
}

/// Lines as git and `leep apply` count them: ended by `\n` only. A lone
/// `\r` is part of its line (`TextDiff::from_lines` would end a line there,
/// and the hunk counts would not match the lines a reader finds).
fn lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

/// `prefix` and `path` as git writes them in a patch header: quoted in C
/// style when the path holds a control character, `"` or `\`, with git's
/// short escapes (`\a` `\b` `\t` `\n` `\v` `\f` `\r`) and octal for the
/// other control characters. A tab would otherwise end the path where a
/// reader expects a timestamp. A bidirectional override or isolate, or a
/// line or paragraph separator, is quoted too, written as its UTF-8 bytes
/// in octal as git writes non-ASCII bytes, so the path cannot reorder the
/// line and still reads back the same (`patch::unquote`, `git apply`).
pub fn quote_path(prefix: &str, path: &str) -> String {
    quote_if(prefix, path, false)
}

/// [`quote_path`], quoted also when `also`: where the plain path could be
/// read another way in the line it goes in.
pub fn quote_if(prefix: &str, path: &str, also: bool) -> String {
    if !also
        && !path
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\')
        && !path.chars().any(|c| is_override(c) || is_separator(c))
    {
        return format!("{prefix}{path}");
    }
    let mut out = String::from("\"");
    out.push_str(prefix);
    for c in path.chars() {
        match c {
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\x0b' => out.push_str("\\v"),
            '\x0c' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\{:03o}", c as u32));
            }
            c if is_override(c) || is_separator(c) => {
                for b in c.to_string().bytes() {
                    out.push_str(&format!("\\{b:03o}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Content a line diff can show: UTF-8 without NUL bytes.
fn as_text(d: &[u8]) -> Option<&str> {
    if d.contains(&0) {
        None
    } else {
        std::str::from_utf8(d).ok()
    }
}

/// Lines added and removed in one file, as its unified diff shows them;
/// `None` counts for a binary file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct FileStat {
    pub path: String,
    pub added: Option<usize>,
    pub removed: Option<usize>,
    /// The old path of a detected rename.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Old and new size of a binary file, in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<(u64, u64)>,
}

/// The [`FileStat`] of the diff [`renamed_diff`] would print, counted from
/// the same line diff without rendering it.
pub fn file_stat(path: &str, from: Option<&str>, old: Side, new: Side) -> FileStat {
    let old_bytes = old.map_or(&[][..], |(d, _)| d);
    let new_bytes = new.map_or(&[][..], |(d, _)| d);
    let mut s = FileStat {
        path: path.to_string(),
        from: from.map(str::to_string),
        ..FileStat::default()
    };
    if old_bytes == new_bytes && old.is_some() && new.is_some() {
        (s.added, s.removed) = (Some(0), Some(0));
        return s;
    }
    match (as_text(old_bytes), as_text(new_bytes)) {
        (Some(o), Some(n)) => {
            let (mut added, mut removed) = (0, 0);
            let (ol, nl) = (lines(o), lines(n));
            for op in TextDiff::from_slices(&ol, &nl).ops() {
                match *op {
                    similar::DiffOp::Equal { .. } => {}
                    similar::DiffOp::Delete { old_len, .. } => removed += old_len,
                    similar::DiffOp::Insert { new_len, .. } => added += new_len,
                    similar::DiffOp::Replace {
                        old_len, new_len, ..
                    } => {
                        removed += old_len;
                        added += new_len;
                    }
                }
            }
            (s.added, s.removed) = (Some(added), Some(removed));
        }
        _ => s.bytes = Some((old_bytes.len() as u64, new_bytes.len() as u64)),
    }
    s
}

/// Files changed, lines inserted and lines deleted over `stats`; binary
/// files count as changed files only.
pub fn stat_totals(stats: &[FileStat]) -> (usize, usize, usize) {
    stats.iter().fold((0, 0, 0), |(f, a, r), s| {
        (f + 1, a + s.added.unwrap_or(0), r + s.removed.unwrap_or(0))
    })
}

/// git's summary line: ` 2 files changed, 3 insertions(+), 1 deletion(-)`.
/// A side with nothing is left out unless both are.
pub fn stat_summary(stats: &[FileStat]) -> String {
    let (files, added, removed) = stat_totals(stats);
    let mut out = format!(" {} changed", plural(files, "file"));
    if added > 0 || removed == 0 {
        out.push_str(&format!(
            ", {added} insertion{}(+)",
            if added == 1 { "" } else { "s" }
        ));
    }
    if removed > 0 || added == 0 {
        out.push_str(&format!(
            ", {removed} deletion{}(-)",
            if removed == 1 { "" } else { "s" }
        ));
    }
    out
}

/// How a rename is named in a stat, as git does: the common leading
/// directories and trailing path outside braces, `a/{b => c}/d`.
pub fn rename_name(from: &str, to: &str) -> String {
    let (a, b) = (from.as_bytes(), to.as_bytes());
    let mut pfx = 0;
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        if x != y {
            break;
        }
        if *x == b'/' {
            pfx = i + 1;
        }
    }
    // Walk back from the ends (the ends themselves match), stopping at the
    // prefix's slash so a suffix may share it.
    let at = |s: &[u8], i: usize| s.get(i).copied().unwrap_or(0);
    let lo = pfx.saturating_sub(1);
    let (mut i, mut j, mut sfx) = (a.len(), b.len(), 0);
    while i >= lo && j >= lo && at(a, i) == at(b, j) {
        if at(a, i) == b'/' {
            sfx = a.len() - i;
        }
        if i == 0 || j == 0 {
            break;
        }
        i -= 1;
        j -= 1;
    }
    if pfx + sfx == 0 {
        return format!("{from} => {to}");
    }
    let a_end = a.len().saturating_sub(sfx).max(pfx);
    let b_end = b.len().saturating_sub(sfx).max(pfx);
    format!(
        "{}{{{} => {}}}{}",
        &from[..pfx],
        &from[pfx..a_end],
        &to[pfx..b_end],
        &from[from.len() - sfx..]
    )
}

/// `n * (width - 1) / max + 1`, git's scale for one graph bar.
fn scale(n: usize, width: usize, max: usize) -> usize {
    if n == 0 {
        0
    } else {
        1 + n * (width.saturating_sub(1)) / max.max(1)
    }
}

/// `leep diff --stat`: git's `--stat` layout within `width` columns (git
/// uses 80 off a terminal). Names are padded to one column and cut from
/// the left with `...` when too long; the `+`/`-` graph is scaled down so
/// the largest change fits.
pub fn stat_text(stats: &[FileStat], width: usize) -> String {
    let names: Vec<String> = stats
        .iter()
        .map(|s| match &s.from {
            Some(f) if f != &s.path => rename_name(f, &s.path),
            _ => s.path.clone(),
        })
        // A path from the server is shown on its row, its width the
        // escaped one.
        .map(|n| one_line(&n))
        .collect();
    let mut max_change = 0;
    let mut bin_width = 0;
    let mut number_width = 0;
    for s in stats {
        match (s.added, s.removed, s.bytes) {
            (Some(a), Some(r), _) => max_change = max_change.max(a + r),
            (_, _, bytes) => {
                let (o, n) = bytes.unwrap_or((0, 0));
                bin_width = bin_width.max(14 + o.to_string().len() + n.to_string().len());
                number_width = 3;
            }
        }
    }
    let max_len = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    number_width = number_width.max(max_change.to_string().len());
    let width = width.max(16 + 6 + number_width) as isize;
    let nw = number_width as isize;
    let mut graph_width = if max_change + 4 > bin_width {
        max_change
    } else {
        bin_width - 4
    } as isize;
    let mut name_width = max_len as isize;
    if name_width + nw + 6 + graph_width > width {
        if graph_width > width * 3 / 8 - nw - 6 {
            graph_width = (width * 3 / 8 - nw - 6).max(6);
        }
        if name_width > width - nw - 6 - graph_width {
            name_width = width - nw - 6 - graph_width;
        } else {
            graph_width = width - nw - 6 - name_width;
        }
    }
    let (graph_width, name_width) = (graph_width.max(0) as usize, name_width.max(0) as usize);
    let mut out = String::new();
    for (s, name) in stats.iter().zip(&names) {
        let len = name.chars().count();
        let (prefix, shown) = if len > name_width {
            let keep = name_width.saturating_sub(3);
            let tail: String = name.chars().skip(len - keep).collect();
            let tail = match tail.find('/') {
                Some(i) => tail[i..].to_string(),
                None => tail,
            };
            ("...", tail)
        } else {
            ("", name.clone())
        };
        let pad = name_width.saturating_sub(prefix.len() + shown.chars().count());
        out.push_str(&format!(" {prefix}{shown}{:pad$} |", ""));
        match (s.added, s.removed) {
            (Some(added), Some(removed)) => {
                let (mut add, mut del) = (added, removed);
                if graph_width <= max_change {
                    let mut total = scale(add + del, graph_width, max_change);
                    if total < 2 && add > 0 && del > 0 {
                        total = 2;
                    }
                    if add < del {
                        add = scale(add, graph_width, max_change);
                        del = total - add;
                    } else {
                        del = scale(del, graph_width, max_change);
                        add = total - del;
                    }
                }
                let n = added + removed;
                out.push_str(&format!(
                    " {n:>number_width$}{}{}{}",
                    if n > 0 { " " } else { "" },
                    "+".repeat(add),
                    "-".repeat(del)
                ));
            }
            _ => {
                out.push_str(&format!(" {:>number_width$}", "Bin"));
                if let Some((o, n)) = s.bytes.filter(|b| *b != (0, 0)) {
                    out.push_str(&format!(" {o} -> {n} bytes"));
                }
            }
        }
        out.push('\n');
    }
    out.push_str(&stat_summary(stats));
    out.push('\n');
    out
}

/// For the tests of each command's line builders: a value with what a
/// terminal would act on, and the check that none of it reaches the lines.
#[cfg(test)]
pub(crate) mod hostile {
    /// An escape sequence, a bell, a carriage return, a line feed and a
    /// right-to-left override, then ordinary text that must come out whole.
    pub const TEXT: &str = "x\u{1b}[31mred\u{7}\rcr\nlf\u{202e}rev é 名前 🦀";
    pub const ORDINARY: &str = "é 名前 🦀";

    /// [`TEXT`] as a JSON string, to put in a fixture.
    pub fn json() -> String {
        serde_json::to_string(TEXT).unwrap()
    }

    /// No line holds a character a terminal acts on, and `ordinary` (the
    /// number of lines that must show the hostile value) shows it whole.
    #[track_caller]
    pub fn assert_plain(lines: &[String], ordinary: usize) {
        for l in lines {
            let raw: Vec<char> = l
                .chars()
                .filter(|&c| {
                    (c.is_control() && c != '\t')
                        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}')
                })
                .collect();
            assert!(raw.is_empty(), "{raw:?} in {l:?}\n{lines:#?}");
        }
        let shown = lines.iter().filter(|l| l.contains(ORDINARY)).count();
        assert!(shown >= ordinary, "{shown} < {ordinary}: {lines:#?}");
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn discarded_paths_are_listed_up_to_a_bound() {
        let paths: Vec<String> = (0..DISCARDED_SHOWN + 3).map(|i| format!("f{i}")).collect();
        let lines = discarded_lines(&paths);
        assert_eq!(lines.len(), DISCARDED_SHOWN + 1);
        assert_eq!(lines[0], "discarded uncommitted f0");
        assert_eq!(
            lines[DISCARDED_SHOWN],
            "discarded 3 more files (`--json` lists every path)"
        );
        assert_eq!(
            discarded_lines(&["a\nb".into()]),
            ["discarded uncommitted a\\nb"]
        );
        assert!(discarded_lines(&[]).is_empty());
    }

    use super::*;

    #[test]
    fn a_name_from_disk_prints_escaped_and_stays_distinct() {
        use std::ffi::OsStr;
        assert_eq!(os_name(OsStr::new("plain é.txt")), "plain é.txt");
        assert_eq!(os_name(OsStr::new("a\u{1b}[31mb")), "a\\u{1b}[31mb");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let n = |b: &[u8]| os_name(OsStr::from_bytes(b));
            assert_eq!(n(b"bad\xff.txt"), "bad\\xff.txt");
            assert_eq!(n(b"\xc3\xa9\xc3"), "é\\xc3", "a cut-off character");
            assert_ne!(n(b"\xfe"), n(b"\xfd"));
        }
    }

    #[test]
    fn a_block_keeps_lines_tabs_and_ordinary_bidi_marks() {
        let ordinary = "שלום \u{200f}עולם\u{200e} مرحبا\u{061c} é 名前 🙂\n\tnext";
        assert_eq!(block(ordinary), ordinary);
        assert_eq!(
            block("a\u{1b}[31mb\rc\u{202e}d\u{2066}e\u{2028}f"),
            "a\\u{1b}[31mb\\rc\\u{202e}d\\u{2066}e\\u{2028}f"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_name_with_an_unpaired_surrogate_prints_escaped() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        let n = |units: &[u16]| os_name(&OsString::from_wide(units));
        assert_eq!(n(&[0x61, 0xd800, 0x62]), "a\\u{d800}b");
        assert_eq!(n(&[0xdc00]), "\\u{dc00}");
        assert_ne!(n(&[0xd800]), n(&[0xdc00]));
        // A paired surrogate is a character, printed as it is.
        assert_eq!(n(&[0xd83d, 0xde42]), "🙂");
    }

    #[test]
    fn prose_keeps_direction_marks_and_names_do_not() {
        let subject = "תיקון \u{200f}באג\u{200e} إصلاح\u{061c}";
        assert_eq!(prose_line(subject), subject);
        assert_eq!(
            content_line(&format!("{subject}\r"), false),
            format!("{subject}\r")
        );
        assert_eq!(prose_line("a\u{202e}b\u{2067}c"), "a\\u{202e}b\\u{2067}c");
        assert_eq!(one_line("a\u{200f}b"), "a\\u{200f}b");
    }

    #[test]
    fn a_name_shows_invisible_characters_and_keeps_joiners() {
        assert_eq!(
            one_line("fn a\u{200b}b\u{2060}\u{feff}\u{e0041}"),
            "fn a\\u{200b}b\\u{2060}\\u{feff}\\u{e0041}"
        );
        for kept in ["می\u{200c}خواهم", "👩\u{200d}💻", "é 名前"] {
            assert_eq!(one_line(kept), kept);
        }
        // Prose and blocks are as before.
        assert_eq!(prose_line("a\u{200b}b"), "a\u{200b}b");
        assert_eq!(block("a\u{200b}b"), "a\u{200b}b");
    }

    #[test]
    fn a_content_line_keeps_one_final_cr_and_its_tabs() {
        let c = |s: &str| content_line(s, false);
        assert_eq!(c("a\tb\r"), "a\tb\r");
        // A CR inside the line is escaped, one ending it kept.
        assert_eq!(c("a\rb\r"), "a\\rb\r");
        assert_eq!(c("secret\rshown"), "secret\\rshown");
        assert_eq!(c("a\r\r"), "a\\r\r");
        assert_eq!(c("x\u{1b}[2J é 🙂"), "x\\u{1b}[2J é 🙂");
        assert_eq!(c("plain"), "plain");
    }

    #[test]
    fn a_content_line_escapes_controls_and_invisible_characters() {
        let c = |s: &str| content_line(s, false);
        // Controls: ESC sequences, BEL, DEL, the one-byte CSI.
        assert_eq!(
            c("\u{1b}]0;title\u{7}\u{1b}[8m\u{7f}\u{9b}2J"),
            "\\u{1b}]0;title\\u{7}\\u{1b}[8m\\u{7f}\\u{9b}2J"
        );
        // Reordering, separators.
        assert_eq!(
            c("a\u{202e}b\u{2066}c\u{2028}"),
            "a\\u{202e}b\\u{2066}c\\u{2028}"
        );
        // Invisible: zero width space, word joiner, invisible operators,
        // tag characters.
        assert_eq!(
            c("a\u{200b}b\u{2060}c\u{2064}d\u{e0041}\u{e007f}"),
            "a\\u{200b}b\\u{2060}c\\u{2064}d\\u{e0041}\\u{e007f}"
        );
        // A byte order mark only first in the file's first line.
        assert_eq!(content_line("\u{feff}fn", true), "\u{feff}fn");
        assert_eq!(c("\u{feff}fn"), "\\u{feff}fn");
        assert_eq!(content_line("a\u{feff}", true), "a\\u{feff}");
        // Kept: tabs, ZWNJ and ZWJ (scripts, emoji), the direction marks.
        for kept in [
            "\tx",
            "می\u{200c}خواهم",
            "👩\u{200d}💻",
            "a\u{200e}b\u{200f}\u{61c}",
        ] {
            assert_eq!(c(kept), kept);
        }
        let mut out = String::new();
        assert!(!push_content_line(&mut out, "plain\r", false));
        assert!(push_content_line(&mut out, "a\u{1b}", false));
    }

    #[test]
    fn server_text_indents_the_lines_after_the_first() {
        assert_eq!(server_text("bad ref"), "bad ref");
        assert_eq!(
            server_text("<html>\r\n<b>502</b>\nleep: done\u{1b}[0m"),
            "<html>\n  <b>502</b>\n  leep: done\\u{1b}[0m"
        );
    }

    #[test]
    fn a_path_with_an_override_is_quoted_as_git_writes_bytes() {
        assert_eq!(quote_path("a/", "plain é.txt"), "a/plain é.txt");
        assert_eq!(quote_path("a/", "שלום\u{200f}.txt"), "a/שלום\u{200f}.txt");
        assert_eq!(
            quote_path("a/", "x\u{202e}y.txt"),
            "\"a/x\\342\\200\\256y.txt\""
        );
    }

    /// git's `quote_c_style`: a short escape where C has one, octal for
    /// the other control characters.
    #[test]
    fn control_characters_are_escaped_as_git_escapes_them() {
        assert_eq!(
            quote_path("a/", "\x07\x08\t\n\x0b\x0c\r\"\\\x01\x1b\x7f"),
            "\"a/\\a\\b\\t\\n\\v\\f\\r\\\"\\\\\\001\\033\\177\""
        );
    }

    #[test]
    fn formats_time() {
        assert_eq!(utc_time(0), "1970-01-01 00:00:00");
        assert_eq!(utc_time(1_760_000_000), "2025-10-09 08:53:20");
    }

    fn blk(path: &str, old: Side, new: Side) -> String {
        git_block(path, path, old, new, None, false).unwrap()
    }

    const REG: FileKind = FileKind::Regular;

    /// Each kind of change, as `git diff -M` (git 2.x) prints it, byte for
    /// byte: the reference text was taken from git itself.
    #[test]
    fn blocks_are_what_git_prints() {
        let text = |b: &'static [u8]| Some((b, REG));
        assert_eq!(
            blk("a.txt", text(b"one\ntwo\n"), text(b"one\n2\n")),
            "diff --git a/a.txt b/a.txt\nindex 814f4a4..99b356d 100644\n--- a/a.txt\n\
             +++ b/a.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+2\n"
        );
        assert_eq!(
            blk("x.bin", text(b"\0\x01"), text(b"\0\x02")),
            "diff --git a/x.bin b/x.bin\nindex bdc955b..8835708 100644\n\
             Binary files a/x.bin and b/x.bin differ\n"
        );
        assert_eq!(
            blk("n", None, text(b"x\n")),
            "diff --git a/n b/n\nnew file mode 100644\nindex 0000000..587be6b\n\
             --- /dev/null\n+++ b/n\n@@ -0,0 +1 @@\n+x\n"
        );
        assert_eq!(
            blk("e", None, text(b"")),
            "diff --git a/e b/e\nnew file mode 100644\nindex 0000000..e69de29\n"
        );
        assert_eq!(
            blk("ee", Some((b"", FileKind::Executable)), None),
            "diff --git a/ee b/ee\ndeleted file mode 100755\nindex e69de29..0000000\n"
        );
        assert_eq!(
            blk("r", None, Some((b"x\n", FileKind::Executable))),
            "diff --git a/r b/r\nnew file mode 100755\nindex 0000000..587be6b\n\
             --- /dev/null\n+++ b/r\n@@ -0,0 +1 @@\n+x\n"
        );
        assert_eq!(
            blk(
                "run",
                text(b"one\n"),
                Some((b"one\n", FileKind::Executable))
            ),
            "diff --git a/run b/run\nold mode 100644\nnew mode 100755\n",
            "a change of mode only has no index line"
        );
        assert_eq!(
            git_block("a", "b", text(b"one\n"), text(b"one\n"), Some(100), false).unwrap(),
            "diff --git a/a b/b\nsimilarity index 100%\nrename from a\nrename to b\n",
            "an exact rename has no index line"
        );
        // A link that became a file: a delete and an add.
        assert_eq!(
            blk("lnk", Some((b"tgt", FileKind::Symlink)), text(b"tgt")),
            "diff --git a/lnk b/lnk\ndeleted file mode 120000\nindex c7e58fc..0000000\n\
             --- a/lnk\n+++ /dev/null\n@@ -1 +0,0 @@\n-tgt\n\\ No newline at end of file\n\
             diff --git a/lnk b/lnk\nnew file mode 100644\nindex 0000000..c7e58fc\n\
             --- /dev/null\n+++ b/lnk\n@@ -0,0 +1 @@\n+tgt\n\\ No newline at end of file\n"
        );
    }

    #[test]
    fn a_rename_with_a_mode_change_and_an_edit_has_every_line_in_git_order() {
        let p = git_block(
            "x",
            "y",
            Some((b"a\nb\nc\n", REG)),
            Some((b"a\nb\nC\n", FileKind::Executable)),
            Some(66),
            false,
        )
        .unwrap();
        assert_eq!(
            p,
            "diff --git a/x b/y\nold mode 100644\nnew mode 100755\nsimilarity index 66%\n\
             rename from x\nrename to y\nindex de98044..6dcce7d\n--- a/x\n+++ b/y\n\
             @@ -1,3 +1,3 @@\n a\n b\n-c\n+C\n"
        );
    }

    #[test]
    fn binary_blocks_say_dev_null_and_carry_full_ids_with_binary() {
        let bin = Some((&b"new\0"[..], REG));
        assert_eq!(
            blk("nb", None, bin),
            "diff --git a/nb b/nb\nnew file mode 100644\nindex 0000000..c984a04\n\
             Binary files /dev/null and b/nb differ\n"
        );
        assert!(blk("nb", bin, None).ends_with("Binary files a/nb and /dev/null differ\n"));
        let p = git_block("nb", "nb", None, bin, None, true).unwrap();
        // `printf 'new\0' | git hash-object --stdin`
        assert!(
            p.starts_with(
                "diff --git a/nb b/nb\nnew file mode 100644\nindex \
                 0000000000000000000000000000000000000000..\
                 c984a0442d5fba744241e9c2dd75d27f612d6cb2\nGIT binary patch\nliteral 4\n"
            ),
            "{p}"
        );
        // The old side, empty: git writes `HcmV?d00001`, another zlib level
        // of the same nothing; both decode alike.
        assert!(p.contains("\n\nliteral 0\nH") && p.ends_with("\n\n"), "{p}");
    }

    #[test]
    fn a_last_line_ending_in_a_bare_carriage_return_has_the_marker() {
        let p = blk("f", Some((b"a\nx\r", REG)), Some((b"a\n", REG)));
        assert!(p.ends_with("-x\r\n\\ No newline at end of file\n"), "{p:?}");
        let p = blk("f", Some((b"a\n", REG)), Some((b"a\ny\r", REG)));
        assert!(p.ends_with("+y\r\n\\ No newline at end of file\n"), "{p:?}");
    }

    #[test]
    fn a_lone_carriage_return_does_not_end_a_line() {
        let d = blk("cr", None, Some((b"a\rb\nc", REG)));
        assert!(
            d.contains("@@ -0,0 +1,2 @@\n+a\rb\n+c\n\\ No newline at end of file\n"),
            "{d:?}"
        );
        let s = file_stat("cr", None, None, Some((b"a\rb\n", REG)));
        assert_eq!(s.added, Some(1));
    }

    #[test]
    fn the_rename_line_of_status_and_log() {
        assert_eq!(rename_line("a", "d/b", 97), "renamed: a -> d/b (97%)");
    }

    fn st(path: &str, from: Option<&str>, lines: Option<(usize, usize)>) -> FileStat {
        FileStat {
            path: path.into(),
            from: from.map(Into::into),
            added: lines.map(|l| l.0),
            removed: lines.map(|l| l.1),
            bytes: None,
        }
    }

    #[test]
    fn stat_matches_git_byte_for_byte() {
        // `git diff --stat -M` of the same change, git 2.x, off a terminal.
        let long = "very/long/directory/name/that/keeps/going/and/going/forever/file.txt";
        let stats = vec![
            st("big.txt", None, Some((200, 99))),
            FileStat {
                bytes: Some((2, 4)),
                ..st("bin.dat", None, None)
            },
            st("d/y/x", Some("d/x"), Some((0, 0))),
            st("run", None, Some((0, 0))),
            st("src/y.rs", Some("src/x.rs"), Some((1, 0))),
            st(long, None, Some((1, 0))),
        ];
        let want = concat!(
            " big.txt                                            | 299 ++++++++++++++-------\n",
            " bin.dat                                            | Bin 2 -> 4 bytes\n",
            " d/{ => y}/x                                        |   0\n",
            " run                                                |   0\n",
            " src/{x.rs => y.rs}                                 |   1 +\n",
            " .../that/keeps/going/and/going/forever/file.txt    |   1 +\n",
            " 6 files changed, 202 insertions(+), 99 deletions(-)\n",
        );
        assert_eq!(stat_text(&stats, 80), want);
    }

    #[test]
    fn small_changes_are_not_scaled() {
        let stats = vec![st("a", None, Some((3, 1))), st("bb", None, Some((0, 2)))];
        assert_eq!(
            stat_text(&stats, 80),
            " a  | 4 +++-\n bb | 2 --\n 2 files changed, 3 insertions(+), 3 deletions(-)\n"
        );
    }

    #[test]
    fn summary_leaves_out_an_empty_side_unless_both_are() {
        assert_eq!(
            stat_summary(&[st("a", None, Some((1, 0)))]),
            " 1 file changed, 1 insertion(+)"
        );
        assert_eq!(
            stat_summary(&[st("a", None, Some((0, 2)))]),
            " 1 file changed, 2 deletions(-)"
        );
        assert_eq!(
            stat_summary(&[st("a", None, Some((0, 0)))]),
            " 1 file changed, 0 insertions(+), 0 deletions(-)"
        );
    }

    #[test]
    fn renames_brace_what_differs() {
        assert_eq!(rename_name("a.txt", "b.txt"), "a.txt => b.txt");
        assert_eq!(rename_name("a/b/c.txt", "a/d/c.txt"), "a/{b => d}/c.txt");
        assert_eq!(rename_name("src/x.rs", "src/y.rs"), "src/{x.rs => y.rs}");
        assert_eq!(rename_name("d/x", "d/y/x"), "d/{ => y}/x");
        assert_eq!(rename_name("d/y/x", "d/x"), "d/{y => }/x");
        assert_eq!(rename_name("x/f", "y/f"), "{x => y}/f");
    }

    #[test]
    fn file_stat_counts_what_the_patch_shows() {
        let old = Some((&b"a\nb\nc\n"[..], FileKind::Regular));
        let new = Some((&b"a\nB\nc\nd\n"[..], FileKind::Regular));
        let s = file_stat("f", None, old, new);
        let patch = blk("f", old, new);
        let count = |c: char| {
            patch
                .lines()
                .filter(|l| l.starts_with(c) && !l.starts_with("+++") && !l.starts_with("---"))
                .count()
        };
        assert_eq!((s.added, s.removed), (Some(count('+')), Some(count('-'))));
        assert_eq!((s.added, s.removed), (Some(2), Some(1)));
        let bin = file_stat("b", None, None, Some((&[0, 1, 2][..], FileKind::Regular)));
        assert_eq!((bin.added, bin.bytes), (None, Some((0, 3))));
        let same = file_stat(
            "m",
            None,
            old,
            Some((&b"a\nb\nc\n"[..], FileKind::Executable)),
        );
        assert_eq!((same.added, same.removed), (Some(0), Some(0)));
    }

    /// [`hunk_lines`] finds the hunks the patch prints, header for header,
    /// and the lines each removes and adds.
    #[test]
    fn hunk_lines_match_the_patch() {
        let old: String = (1..=40).map(|i| format!("line {i}\n")).collect();
        let mut new = old.replace("line 3\n", "three\n").replace("line 20\n", "");
        new.push_str("end");
        for (o, n) in [
            (old.as_str(), new.as_str()),
            ("", "a\nb\n"),
            ("a\nb\n", ""),
            ("x", "y"),
        ] {
            let block = git_block(
                "f",
                "f",
                Some((o.as_bytes(), FileKind::Regular)),
                Some((n.as_bytes(), FileKind::Regular)),
                None,
                false,
            )
            .unwrap();
            let printed: Vec<&str> = block.lines().filter(|l| l.starts_with("@@ ")).collect();
            let found = hunk_lines(o, n);
            let header = |h: &HunkLines| {
                let side = |s: usize, l: usize| match l {
                    1 => s.to_string(),
                    _ => format!("{s},{l}"),
                };
                format!(
                    "@@ -{} +{} @@",
                    side(h.old_start, h.old_lines),
                    side(h.new_start, h.new_lines)
                )
            };
            let made: Vec<String> = found.iter().map(header).collect();
            assert_eq!(made, printed, "{o:?} -> {n:?}");
        }
        let found = hunk_lines(&old, &new);
        assert_eq!(found[0].changed, [(true, 3), (false, 3)]);
        assert_eq!(found[1].changed, [(true, 20)]);
        assert_eq!(found[2].changed, [(false, 40)]);
    }
}

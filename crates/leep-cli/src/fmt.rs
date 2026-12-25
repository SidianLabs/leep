//! Human-readable rendering helpers: dates, short ids and file diffs.

use leep_core::FileKind;
use serde::Serialize;
use similar::TextDiff;

pub fn short(id: impl std::fmt::Display) -> String {
    id.to_string().chars().take(12).collect()
}

/// Text someone else wrote (a CI summary, a changeset title), made safe to
/// print on one line: control characters and the bidirectional and line
/// separator controls are shown escaped (`\n`, `\u{1b}`, `\u{202e}`), so
/// the text cannot start a line of its own, reorder what follows or drive
/// the terminal. Everything else prints as written, accents and emoji
/// included. A backslash is kept too, so a literal `\n` typed in the text
/// reads the same as an escaped newline: harmless, as neither breaks the line.
pub fn one_line(s: &str) -> String {
    escape_but(s, |_| false)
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

/// A matched line of a file (search results): [`prose_line`], except that
/// a single `\r` at its very end is left alone, so a file with CRLF line
/// ends prints as it is. Any other `\r` is escaped.
pub fn content_line(s: &str) -> String {
    match s.strip_suffix('\r') {
        Some(body) => prose_line(body) + "\r",
        None => prose_line(s),
    }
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

fn kind_name(k: FileKind) -> &'static str {
    match k {
        FileKind::Regular => "regular",
        FileKind::Executable => "executable",
        FileKind::Symlink => "symlink",
    }
}

/// One side of a file diff: content and kind.
pub type Side<'a> = Option<(&'a [u8], FileKind)>;

/// Unified diff for one path; "Binary files differ" for non-UTF-8 or NUL data.
pub fn file_diff(path: &str, old: Side, new: Side) -> String {
    renamed_diff(path, path, old, new)
}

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

/// [`file_diff`] for a file that moved from `from` to `to`. An unchanged
/// content prints nothing, so an exact rename is just its `renamed:` line.
pub fn renamed_diff(from: &str, to: &str, old: Side, new: Side) -> String {
    renamed_patch(from, to, old, new, false, false)
}

/// A file added or deleted whose mode the plain block cannot say: an
/// empty one (no hunk at all), an executable or a link.
pub fn needs_header(old: Side, new: Side) -> bool {
    match (old, new) {
        (None, Some((d, k))) | (Some((d, k)), None) => d.is_empty() || k != FileKind::Regular,
        _ => false,
    }
}

/// [`renamed_diff`], and with `binary` a binary file's content as git's
/// `GIT binary patch` (the new side, then the old), so `leep apply` can
/// take it. `headed`: the caller wrote the block's `diff --git` header.
pub fn renamed_patch(
    from: &str,
    to: &str,
    old: Side,
    new: Side,
    binary: bool,
    headed: bool,
) -> String {
    let mut out = String::new();
    let a = old.map_or("/dev/null".to_string(), |_| quote_path("a/", from));
    let b = new.map_or("/dev/null".to_string(), |_| quote_path("b/", to));
    // A file added or deleted says its mode only in git's header: without
    // it an empty file's block would be empty and the change lost, and an
    // executable or a link would be made a plain file. A patch of several
    // files with one such block heads every block
    // ([`crate::commands::diff::Item::patch`]): a `---` after a block with
    // no hunk would otherwise be read as part of it.
    if !headed && needs_header(old, new) {
        let added_or_deleted = match (old, new) {
            (None, Some((d, k))) => Some(("new", d, k)),
            (Some((d, k)), None) => Some(("deleted", d, k)),
            _ => None,
        };
        if let Some((what, d, k)) = added_or_deleted {
            out.push_str(&format!(
                "diff --git {} {}\n{what} file mode {}\n",
                quote_path("a/", from),
                quote_path("b/", to),
                crate::patch::mode_of_kind(k)
            ));
            if d.is_empty() {
                return out;
            }
        }
    }
    if let (Some((_, ok)), Some((_, nk))) = (old, new) {
        if ok != nk {
            out.push_str(&format!(
                "mode change {}: {} -> {}\n",
                quote_if("", to, to.starts_with('"')),
                kind_name(ok),
                kind_name(nk)
            ));
        }
    }
    let old_bytes = old.map_or(&[][..], |(d, _)| d);
    let new_bytes = new.map_or(&[][..], |(d, _)| d);
    if old_bytes == new_bytes && old.is_some() && new.is_some() {
        return out;
    }
    match (as_text(old_bytes), as_text(new_bytes)) {
        (Some(o), Some(n)) => {
            let (ol, nl) = (lines(o), lines(n));
            let diff = TextDiff::configure()
                .newline_terminated(true)
                .diff_slices(&ol, &nl);
            // Written here rather than by `similar`, which takes a last
            // line ending in a bare `\r` for one that ends: it would write
            // neither the `\n` nor the `\ No newline` marker.
            let mut udiff = diff.unified_diff();
            udiff.context_radius(3);
            for (k, hunk) in udiff.iter_hunks().enumerate() {
                if k == 0 {
                    out.push_str(&format!("--- {a}\n+++ {b}\n"));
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
        _ => {
            out.push_str(&format!("Binary files {a} and {b} differ\n"));
            if binary {
                out.push_str("GIT binary patch\n");
                out.push_str(&crate::patch::literal_block(new_bytes));
                out.push_str(&crate::patch::literal_block(old_bytes));
            }
        }
    }
    out
}

/// Lines as git and `leep apply` count them: ended by `\n` only. A lone
/// `\r` is part of its line (`TextDiff::from_lines` would end a line there,
/// and the hunk counts would not match the lines a reader finds).
fn lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

/// `prefix` and `path` as git writes them in a patch header: quoted in C
/// style when the path holds a control character, `"` or `\`. A tab would
/// otherwise end the path where a reader expects a timestamp. A
/// bidirectional override or isolate, or a line or paragraph separator, is
/// quoted too, written as its UTF-8 bytes in octal as git writes non-ASCII
/// bytes, so the path cannot reorder the line and still reads back the
/// same (`patch::unquote`, `git apply`).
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
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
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
            content_line(&format!("{subject}\r")),
            format!("{subject}\r")
        );
        assert_eq!(prose_line("a\u{202e}b\u{2067}c"), "a\\u{202e}b\\u{2067}c");
        assert_eq!(one_line("a\u{200f}b"), "a\\u{200f}b");
    }

    #[test]
    fn a_content_line_keeps_one_final_cr_and_its_tabs() {
        assert_eq!(content_line("a\tb\r"), "a\tb\r");
        assert_eq!(content_line("a\rb\r"), "a\\rb\r");
        assert_eq!(content_line("a\r\r"), "a\\r\r");
        assert_eq!(content_line("x\u{1b}[2J é 🙂"), "x\\u{1b}[2J é 🙂");
        assert_eq!(content_line("plain"), "plain");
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

    #[test]
    fn formats_time() {
        assert_eq!(utc_time(0), "1970-01-01 00:00:00");
        assert_eq!(utc_time(1_760_000_000), "2025-10-09 08:53:20");
    }

    #[test]
    fn text_and_binary_diffs() {
        let d = file_diff(
            "a.txt",
            Some((b"one\ntwo\n", FileKind::Regular)),
            Some((b"one\n2\n", FileKind::Regular)),
        );
        assert!(d.contains("--- a/a.txt") && d.contains("-two") && d.contains("+2"));
        let b = file_diff(
            "x.bin",
            Some((&[0, 1], FileKind::Regular)),
            Some((&[0, 2], FileKind::Regular)),
        );
        assert!(b.contains("Binary files"));
        let add = file_diff("n", None, Some((b"x\n", FileKind::Regular)));
        assert!(add.contains("--- /dev/null") && add.contains("+x"));
    }

    #[test]
    fn a_last_line_ending_in_a_bare_carriage_return_has_the_marker() {
        let p = renamed_patch(
            "f",
            "f",
            Some((&b"a\nx\r"[..], FileKind::Regular)),
            Some((&b"a\n"[..], FileKind::Regular)),
            false,
            false,
        );
        assert!(p.ends_with("-x\r\n\\ No newline at end of file\n"), "{p:?}");
        let p = renamed_patch(
            "f",
            "f",
            Some((&b"a\n"[..], FileKind::Regular)),
            Some((&b"a\ny\r"[..], FileKind::Regular)),
            false,
            false,
        );
        assert!(p.ends_with("+y\r\n\\ No newline at end of file\n"), "{p:?}");
    }

    #[test]
    fn an_empty_or_unplain_file_added_or_deleted_says_its_mode() {
        let empty = Some((&b""[..], FileKind::Regular));
        assert_eq!(
            file_diff("e", None, empty),
            "diff --git a/e b/e\nnew file mode 100644\n"
        );
        let exec = Some((&b""[..], FileKind::Executable));
        assert_eq!(
            file_diff("e", exec, None),
            "diff --git a/e b/e\ndeleted file mode 100755\n"
        );
        // A new executable or link says its mode before its hunk; a plain
        // file as before.
        let run = Some((&b"x\n"[..], FileKind::Executable));
        assert_eq!(
            file_diff("r", None, run),
            "diff --git a/r b/r\nnew file mode 100755\n--- /dev/null\n+++ b/r\n@@ -0,0 +1 @@\n+x\n"
        );
        let plain = Some((&b"x\n"[..], FileKind::Regular));
        assert_eq!(
            file_diff("r", None, plain),
            "--- /dev/null\n+++ b/r\n@@ -0,0 +1 @@\n+x\n"
        );
    }

    #[test]
    fn a_lone_carriage_return_does_not_end_a_line() {
        let d = file_diff("cr", None, Some((b"a\rb\nc", FileKind::Regular)));
        assert!(
            d.contains("@@ -0,0 +1,2 @@\n+a\rb\n+c\n\\ No newline at end of file\n"),
            "{d:?}"
        );
        let s = file_stat("cr", None, None, Some((b"a\rb\n", FileKind::Regular)));
        assert_eq!(s.added, Some(1));
    }

    #[test]
    fn renamed_diffs_name_both_paths() {
        assert_eq!(rename_line("a", "d/b", 97), "renamed: a -> d/b (97%)");
        let same = Some((&b"one\n"[..], FileKind::Regular));
        assert_eq!(renamed_diff("a", "b", same, same), "");
        let d = renamed_diff("a", "b", same, Some((b"one\ntwo\n", FileKind::Regular)));
        assert!(
            d.contains("--- a/a\n+++ b/b\n") && d.contains("+two"),
            "{d}"
        );
        let m = renamed_diff(
            "run",
            "bin/run",
            same,
            Some((b"one\n", FileKind::Executable)),
        );
        assert_eq!(m, "mode change bin/run: regular -> executable\n");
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
        let patch = file_diff("f", old, new);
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
}

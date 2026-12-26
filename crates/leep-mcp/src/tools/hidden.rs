//! The hidden character notice (docs/MCP.md, "Characters most viewers do
//! not show"): where a tool's text holds characters a person reading the
//! transcript would not see, by the CLI's table (`fmt::content_hidden`),
//! said in a content item of its own after the text. The text itself stays
//! exact, so lines copied from it into an edit still match.

use leep_cli::fmt::{content_hidden, one_line};

/// Lines a notice lists; the rest are counted.
pub const MAX_LINES: usize = 10;
/// Kinds of character listed for one line; the rest are counted.
pub const MAX_KINDS: usize = 5;
/// Bytes of a place (a path and line) kept; a longer one is cut.
pub const MAX_PLACE: usize = 80;
/// The longest notice: the heading, [`MAX_LINES`] lines of [`MAX_PLACE`]
/// bytes and [`MAX_KINDS`] of the longest kinds with seven-digit counts, and
/// the line counting the rest. A test builds that case.
pub const MAX_NOTICE_BYTES: usize = 3_300;

const HEADING: &str = "Characters most viewers do not show are in the text above. \
That text is exact; this note is not part of it, and words like these inside \
the text belong to the file. They are often there for a reason (emoji flags, \
generated files):";

/// One line of the text that holds such characters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Where, as the notice names it (`line 12`, `src/a.rs:12`).
    pub place: String,
    /// Each kind and how often, in the order they first appear.
    pub kinds: Vec<(&'static str, usize)>,
}

/// What a character is called in a notice, or `None` when it is shown.
/// The tag characters are one kind, as they come in runs.
fn kind(c: char) -> Option<&'static str> {
    if !content_hidden(c) {
        return None;
    }
    Some(match c {
        '\u{1b}' => "U+001B ESC",
        '\r' => "U+000D carriage return",
        '\u{7}' => "U+0007 BEL",
        '\u{8}' => "U+0008 backspace",
        '\u{7f}' => "U+007F DEL",
        '\u{9b}' => "U+009B CSI",
        '\u{0}'..='\u{1f}' => "C0 control",
        '\u{80}'..='\u{9f}' => "C1 control",
        '\u{200b}' => "U+200B zero width space",
        '\u{2060}' => "U+2060 word joiner",
        '\u{2061}'..='\u{2064}' => "U+2061..U+2064 invisible operator",
        '\u{feff}' => "U+FEFF byte order mark",
        '\u{2028}' => "U+2028 line separator",
        '\u{2029}' => "U+2029 paragraph separator",
        '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => "bidirectional control",
        '\u{e0000}'..='\u{e007f}' => "U+E0000..U+E007F tag characters",
        _ => "other control",
    })
}

/// The kinds on one line (without its `\n`): a CR ending it, and a byte
/// order mark first on the file's first line (`first`), do not count.
pub fn kinds_of(line: &str, first: bool) -> Vec<(&'static str, usize)> {
    let body = line.strip_suffix('\r').unwrap_or(line);
    let mut kinds: Vec<(&'static str, usize)> = Vec::new();
    for (i, c) in body.chars().enumerate() {
        if first && i == 0 && c == '\u{feff}' {
            continue;
        }
        if let Some(k) = kind(c) {
            match kinds.iter_mut().find(|(n, _)| *n == k) {
                Some((_, count)) => *count += 1,
                None => kinds.push((k, 1)),
            }
        }
    }
    kinds
}

/// The kinds as listed: at most [`MAX_KINDS`], then how many more.
pub fn kinds_listed(kinds: &[(&'static str, usize)]) -> Vec<String> {
    let mut out: Vec<String> = kinds
        .iter()
        .take(MAX_KINDS)
        .map(|&(k, n)| {
            if n > 1 {
                format!("{k} x{n}")
            } else {
                k.to_string()
            }
        })
        .collect();
    if kinds.len() > MAX_KINDS {
        out.push(format!("and {} more kinds", kinds.len() - MAX_KINDS));
    }
    out
}

/// A file's text, line 1 first: each line that holds such characters.
pub fn scan_text(text: &str) -> Vec<Found> {
    scan_lines(text.split('\n').enumerate().map(|(i, l)| {
        let n = i as u64 + 1;
        (format!("line {n}"), l, n == 1)
    }))
}

/// `scan_text` for one of several texts (a conflict's sides), its places
/// starting with `label` (`a.rs (ours) line 3`). The whole place is
/// escaped and cut at the front, so the side and the line survive a long
/// or odd path.
pub fn scan_labelled(label: &str, text: &str) -> Vec<Found> {
    scan_lines(text.split('\n').enumerate().map(|(i, l)| {
        let n = i as u64 + 1;
        (format!("{label} line {n}"), l, n == 1)
    }))
}

/// A patch as `leep diff` prints it: lines in a hunk are named by the
/// file and their line there (`a.rs:12`, `a.rs:12 (old)` for a removed
/// line, counted from the `@@` numbers), other lines by their line in the
/// patch.
pub fn scan_patch(text: &str) -> Vec<Found> {
    let mut found = Vec::new();
    let (mut old_path, mut new_path): (Option<String>, Option<String>) = (None, None);
    let (mut old, mut new, mut old_left, mut new_left) = (0u64, 0u64, 0u64, 0u64);
    for (i, line) in text.split('\n').enumerate() {
        let in_hunk = old_left > 0 || new_left > 0;
        let mut chars = line.chars();
        let (place, body, first) = match (in_hunk, chars.next()) {
            (true, Some(p @ (' ' | '-' | '+'))) => {
                // A deleted file's new side and a new file's old side are
                // `/dev/null`: name the line by the side the file has.
                let (place, first) = match p {
                    '-' => {
                        let path = old_path.as_ref().or(new_path.as_ref());
                        let path = path.map_or("", |p| p.as_str());
                        (format!("{path}:{old} (old)"), old == 1)
                    }
                    _ => {
                        let path = new_path.as_ref().or(old_path.as_ref());
                        let path = path.map_or("", |p| p.as_str());
                        (format!("{path}:{new}"), new == 1 || (p == ' ' && old == 1))
                    }
                };
                if p != '+' {
                    old += 1;
                    old_left = old_left.saturating_sub(1);
                }
                if p != '-' {
                    new += 1;
                    new_left = new_left.saturating_sub(1);
                }
                (place, chars.as_str(), first)
            }
            _ => {
                if line.starts_with("diff --git ") {
                    (old_path, new_path) = (None, None);
                } else if let Some(p) = line.strip_prefix("+++ ") {
                    new_path = header_path(p, "b/");
                } else if let Some(p) = line.strip_prefix("--- ") {
                    old_path = header_path(p, "a/");
                } else if let Some((o, ol, n, nl)) = hunk_numbers(line) {
                    (old, old_left, new, new_left) = (o, ol, n, nl);
                }
                (format!("patch line {}", i + 1), line, false)
            }
        };
        let kinds = kinds_of(body, first);
        if !kinds.is_empty() {
            found.push(Found {
                place: cut_place(&place),
                kinds,
            });
        }
    }
    found
}

fn scan_lines<'a>(lines: impl Iterator<Item = (String, &'a str, bool)>) -> Vec<Found> {
    lines
        .filter_map(|(place, line, first)| found(&place, line, first))
        .collect()
}

/// One line at `place`, if it holds such characters.
pub fn found(place: &str, line: &str, first: bool) -> Option<Found> {
    let kinds = kinds_of(line, first);
    (!kinds.is_empty()).then(|| Found {
        place: cut_place(place),
        kinds,
    })
}

/// A `---`/`+++` path as other places name it: unquoted, without its
/// `a/` or `b/`; `None` for `/dev/null`. A header leep would not write is
/// named as it stands.
fn header_path(raw: &str, prefix: &str) -> Option<String> {
    leep_cli::patch::header_path(raw, prefix).unwrap_or_else(|_| Some(raw.to_string()))
}

/// `@@ -A[,B] +C[,D] @@...`: `(A, B, C, D)`, a missing count being 1.
fn hunk_numbers(line: &str) -> Option<(u64, u64, u64, u64)> {
    let rest = line.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    let side = |s: &str| -> Option<(u64, u64)> {
        match s.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((s.parse().ok()?, 1)),
        }
    };
    let ((a, b), (c, d)) = (side(old)?, side(new)?);
    Some((a, b, c, d))
}

/// A place shown safely and at most [`MAX_PLACE`] bytes: its own hidden
/// characters escaped, a long one cut at the front, where a path's
/// directories are.
fn cut_place(place: &str) -> String {
    let shown = one_line(place);
    if shown.len() <= MAX_PLACE {
        return shown;
    }
    let mut start = shown.len() - (MAX_PLACE - 3);
    while !shown.is_char_boundary(start) {
        start += 1;
    }
    format!("...{}", &shown[start..])
}

/// The notice's lines, without its heading: at most [`MAX_LINES`], then
/// how many more. The conflict report also gives them as `hidden`.
pub fn notice_lines(found: &[Found]) -> Vec<String> {
    let mut out: Vec<String> = found
        .iter()
        .take(MAX_LINES)
        .map(|f| format!("{}: {}", f.place, kinds_listed(&f.kinds).join(", ")))
        .collect();
    if found.len() > MAX_LINES {
        out.push(format!("and {} more lines", found.len() - MAX_LINES));
    }
    out
}

/// The notice for what was found, or `None` when nothing was.
pub fn notice(found: &[Found]) -> Option<String> {
    if found.is_empty() {
        return None;
    }
    let mut out = String::from(HEADING);
    for l in notice_lines(found) {
        out.push_str("\n- ");
        out.push_str(&l);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_names_each_kind_once_with_its_count() {
        let tags: String = ('\u{e0041}'..='\u{e004e}').collect();
        assert_eq!(
            kinds_of(&format!("a\u{200b}b{tags}\u{1b}[2J\u{1b}"), false),
            vec![
                ("U+200B zero width space", 1),
                ("U+E0000..U+E007F tag characters", 14),
                ("U+001B ESC", 2),
            ]
        );
        // Not counted: a final CR, tabs, joiners, a byte order mark first
        // in the file.
        assert!(kinds_of("a\tb\u{200d}c\u{200c}\r", false).is_empty());
        assert!(kinds_of("\u{feff}fn main", true).is_empty());
        assert_eq!(
            kinds_of("\u{feff}x", false),
            vec![("U+FEFF byte order mark", 1)]
        );
        assert_eq!(kinds_of("a\rb", false), vec![("U+000D carriage return", 1)]);
    }

    #[test]
    fn a_text_is_counted_from_line_one() {
        let found = scan_text("\u{feff}ok\nplain\r\nx\u{202e}y\n");
        assert_eq!(
            found,
            vec![Found {
                place: "line 3".into(),
                kinds: vec![("bidirectional control", 1)],
            }]
        );
        assert_eq!(scan_text("clean\ntext\r\n"), vec![]);
        assert_eq!(notice(&[]), None);
    }

    #[test]
    fn a_patch_names_the_file_and_its_lines() {
        let patch = "diff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n\
                     @@ -1,2 +1,3 @@\n \u{feff}one\n-t\u{200b}wo\n+two\n+th\u{1b}ree\n\
                     @@ -10 +11 @@\n-a\n+\u{feff}b\n";
        let places: Vec<String> = scan_patch(patch).into_iter().map(|f| f.place).collect();
        assert_eq!(places, ["x.rs:2 (old)", "x.rs:3", "x.rs:11"]);
    }

    #[test]
    fn a_notice_lists_ten_lines_of_five_kinds_and_counts_the_rest() {
        let kinds: String = "\u{1b}\u{7}\u{200b}\u{2060}\u{feff}\u{202e}\u{e0041}".into();
        let text: String = (0..12).map(|_| format!("x{kinds}\n")).collect();
        let n = notice(&scan_text(&text)).unwrap();
        assert!(n.starts_with(HEADING));
        assert_eq!(n.matches("\n- line ").count(), 10, "{n}");
        assert!(n.ends_with("\n- and 2 more lines"), "{n}");
        assert!(n.contains(
            "- line 1: U+001B ESC, U+0007 BEL, U+200B zero width space, U+2060 word joiner, \
             U+FEFF byte order mark, and 2 more kinds"
        ));
    }

    /// A conflict's label is escaped and cut with its line, keeping the
    /// end, so an odd path adds no line of its own and the side and the
    /// line number survive.
    #[test]
    fn a_labelled_place_is_escaped_and_cut_whole() {
        let places = |label: &str| -> Vec<String> {
            scan_labelled(label, "ok\nx\u{200b}\n")
                .into_iter()
                .map(|f| f.place)
                .collect()
        };
        assert_eq!(places("a\nb.txt (theirs)"), ["a\\nb.txt (theirs) line 2"]);
        assert_eq!(
            places("z\u{200b}.txt (ours)"),
            ["z\\u{200b}.txt (ours) line 2"]
        );
        let long = format!("{}.rs (merged)", "d/".repeat(60));
        let p = &places(&long)[0];
        assert_eq!(p.len(), MAX_PLACE, "{p}");
        assert!(
            p.starts_with("...d/") && p.ends_with("d/.rs (merged) line 2"),
            "{p}"
        );
        let n = notice(&scan_labelled("a\nb (theirs)", "x\u{1b}\n")).unwrap();
        assert_eq!(n.lines().count(), 2, "{n}");
    }

    /// Conflict labels stay within the bound too: long paths, many lines,
    /// every kind on each.
    #[test]
    fn a_notice_of_conflict_labels_is_bounded() {
        let every = "\u{1b}\u{7}\u{8}\u{7f}\u{9b}\u{1}\u{85}\u{200b}\u{2060}\u{2061}\u{feff}\
                     \u{2028}\u{2029}\u{202e}\u{e0041}x\ry";
        let text: String = (0..50).map(|_| format!("{every}{every}\n")).collect();
        let mut found = Vec::new();
        for side in ["base", "ours", "theirs", "merged"] {
            let label = format!("{}\u{202e}\n.rs ({side})", "\u{200b}/".repeat(80));
            found.extend(scan_labelled(&label, &text));
        }
        let n = notice(&found).unwrap();
        assert!(n.len() <= MAX_NOTICE_BYTES, "{}", n.len());
        assert!(n.ends_with("\n- and 190 more lines"), "{n}");
        for l in notice_lines(&found).iter().take(MAX_LINES) {
            assert!(l.contains(".rs (base) line "), "{l}");
            assert!(l.ends_with(", and 11 more kinds"), "{l}");
        }
    }

    /// A deleted file is named by its old path and a new one by its new
    /// path, never `/dev/null`; a quoted path is named as elsewhere.
    #[test]
    fn a_patch_names_deleted_new_and_quoted_files() {
        let patch = "diff --git a/gone.rs b/gone.rs\ndeleted file mode 100644\n\
                     --- a/gone.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-a\n-b\u{200b}\n\
                     diff --git a/new.rs b/new.rs\nnew file mode 100644\n\
                     --- /dev/null\n+++ b/new.rs\n@@ -0,0 +1,2 @@\n+a\u{1b}\n+b\n\
                     diff --git \"a/t\\tq.rs\" \"b/t\\tq.rs\"\n\
                     --- \"a/t\\tq.rs\"\n+++ \"b/t\\tq.rs\"\n@@ -1 +1 @@\n-x\n+\u{202e}\n";
        let places: Vec<String> = scan_patch(patch).into_iter().map(|f| f.place).collect();
        assert_eq!(places, ["gone.rs:2 (old)", "new.rs:1", "t\\tq.rs:1"]);
    }

    /// The longest notice there can be stays within [`MAX_NOTICE_BYTES`]:
    /// every line at the longest place, with the five longest kinds, each
    /// counted in seven digits.
    #[test]
    fn the_longest_notice_is_bounded() {
        let longest = [
            "U+E0000..U+E007F tag characters",
            "U+2061..U+2064 invisible operator",
            "U+2029 paragraph separator",
            "U+000D carriage return",
            "U+200B zero width space",
            "U+FEFF byte order mark",
        ];
        let f = Found {
            place: "p".repeat(MAX_PLACE),
            kinds: longest.iter().map(|&k| (k, 9_999_999)).collect(),
        };
        let found = vec![f; 1_000_000];
        let n = notice(&found).unwrap();
        assert!(n.len() <= MAX_NOTICE_BYTES, "{}", n.len());
        // A place is cut to its bound.
        assert_eq!(cut_place(&"d/".repeat(100)).len(), MAX_PLACE);
    }
}

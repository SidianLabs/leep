//! Colour and paging for human output. Colour is decided once per process
//! (`--color`, `NO_COLOR`, `CLICOLOR_FORCE`, `CLICOLOR`, `TERM`, whether
//! stdout is a terminal); JSON output is never coloured or paged. Plain ANSI
//! escapes and `std::io::IsTerminal`, so no dependency is needed.

use std::borrow::Cow;
use std::io::IsTerminal;
#[cfg(unix)]
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

/// `--color`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorChoice {
    /// Colour when stdout is a terminal, unless the environment says no.
    #[default]
    Auto,
    Always,
    Never,
}

static COLOR: OnceLock<bool> = OnceLock::new();
static FOR_EYES: OnceLock<bool> = OnceLock::new();
static TTY: OnceLock<bool> = OnceLock::new();
/// Set when a file's line was shown escaped, for the note after the output.
static ESCAPED: AtomicBool = AtomicBool::new(false);

/// Whether to colour, from the flag, an environment lookup and whether
/// stdout is a terminal. In `auto`: `NO_COLOR` (any non-empty value) wins,
/// then `CLICOLOR_FORCE` (non-empty, not `0`), then `CLICOLOR=0` and
/// `TERM=dumb` turn it off; otherwise colour exactly on a terminal.
pub fn decide_color(
    choice: ColorChoice,
    stdout_is_tty: bool,
    var: impl Fn(&str) -> Option<String>,
) -> bool {
    let set = |k: &str| var(k).filter(|v| !v.is_empty());
    match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => {
            if set("NO_COLOR").is_some() {
                false
            } else if set("CLICOLOR_FORCE").is_some_and(|v| v != "0") {
                true
            } else if set("CLICOLOR").is_some_and(|v| v == "0")
                || set("TERM").is_some_and(|v| v == "dumb")
            {
                false
            } else {
                stdout_is_tty
            }
        }
    }
}

/// Decide colour for this process. Called once from `main`; library callers
/// that never call it get no colour.
pub fn init(choice: ColorChoice) {
    let tty = std::io::stdout().is_terminal();
    let on = decide_color(choice, tty, |k| std::env::var(k).ok());
    let _ = COLOR.set(on);
    let _ = FOR_EYES.set(tty || on);
    let _ = TTY.set(tty);
}

/// Whether stdout is a terminal, as `init` found it; `false` for library
/// callers.
pub fn stdout_tty() -> bool {
    TTY.get().copied().unwrap_or(false)
}

/// Record that a file's line was shown escaped, for [`escaped_note`].
pub fn mark_escaped() {
    ESCAPED.store(true, Ordering::Relaxed);
}

/// Whether the output is for a person to read: stdout is a terminal (the
/// only case the pager runs in) or colour is on, which no patch reader
/// takes anyway. Only then are file lines shown escaped; into a file or a
/// pipe without colour they stay byte for byte, as `leep apply` and git
/// read them.
pub fn for_eyes() -> bool {
    FOR_EYES.get().copied().unwrap_or(false)
}

/// The note for stderr once the output (and its pager) is done, when a
/// file's line was shown escaped.
pub fn escaped_note() -> Option<&'static str> {
    ESCAPED.load(Ordering::Relaxed).then_some(
        "(control and invisible characters in file lines are shown as \\u{..}; \
         redirect the output to a file for the bytes)",
    )
}

/// A line of a file (no `\n`) as [`for_eyes`] output shows it, by
/// [`crate::fmt::content_line`]. `first`: the file's first line.
pub fn shown_line(line: &str, first: bool) -> Cow<'_, str> {
    if !for_eyes() {
        return Cow::Borrowed(line);
    }
    let mut out = String::with_capacity(line.len());
    if crate::fmt::push_content_line(&mut out, line, first) {
        ESCAPED.store(true, Ordering::Relaxed);
        Cow::Owned(out)
    } else {
        Cow::Borrowed(line)
    }
}

/// Each line of `text` through [`crate::fmt::push_content_line`], its
/// first line the file's first; whether any character was escaped.
pub fn escape_text(text: &str) -> (String, bool) {
    let mut out = String::with_capacity(text.len());
    let mut escaped = false;
    for (i, line) in text.split_inclusive('\n').enumerate() {
        let (body, end) = split_end(line);
        escaped |= crate::fmt::push_content_line(&mut out, body, i == 0);
        out.push_str(end);
    }
    (out, escaped)
}

fn split_end(line: &str) -> (&str, &str) {
    match line.strip_suffix('\n') {
        Some(b) => (b, "\n"),
        None => (line, ""),
    }
}

/// A patch's lines through [`crate::fmt::push_content_line`]. Inside a
/// hunk the `+`, `-` or ` ` stays and the rest is the file's line, counted
/// from the `@@` numbers, so a byte order mark is kept only on line 1.
/// Header lines (their paths already quoted) go through it whole.
fn escape_patch(text: &str) -> (String, bool) {
    let mut out = String::with_capacity(text.len());
    let mut escaped = false;
    // The next old and new line numbers, and how many of each remain.
    let (mut old, mut new, mut old_left, mut new_left) = (0u64, 0u64, 0u64, 0u64);
    for line in text.split_inclusive('\n') {
        let (body, end) = split_end(line);
        let in_hunk = old_left > 0 || new_left > 0;
        let mut chars = body.chars();
        match (in_hunk, chars.next()) {
            (true, Some(p @ (' ' | '-' | '+'))) => {
                let rest = chars.as_str();
                let first = match p {
                    ' ' => old == 1 || new == 1,
                    '-' => old == 1,
                    _ => new == 1,
                };
                if p != '+' {
                    old += 1;
                    old_left = old_left.saturating_sub(1);
                }
                if p != '-' {
                    new += 1;
                    new_left = new_left.saturating_sub(1);
                }
                out.push(p);
                escaped |= crate::fmt::push_content_line(&mut out, rest, first);
            }
            _ => {
                if let Some((o, ol, n, nl)) = hunk_numbers(body) {
                    (old, old_left, new, new_left) = (o, ol, n, nl);
                }
                escaped |= crate::fmt::push_content_line(&mut out, body, false);
            }
        }
        out.push_str(end);
    }
    (out, escaped)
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

pub fn color() -> bool {
    COLOR.get().copied().unwrap_or(false)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Bold,
    Red,
    Green,
    Yellow,
    Cyan,
}

impl Style {
    fn code(self) -> &'static str {
        match self {
            Style::Bold => "1",
            Style::Red => "31",
            Style::Green => "32",
            Style::Yellow => "33",
            Style::Cyan => "36",
        }
    }
}

/// `s` in `style` when colour is on, else unchanged.
pub fn paint(s: &str, style: Style) -> String {
    paint_if(color(), s, style)
}

fn paint_if(on: bool, s: &str, style: Style) -> String {
    if on {
        format!("\x1b[{}m{s}\x1b[0m", style.code())
    } else {
        s.to_string()
    }
}

/// A unified diff with added lines green, removed red, hunk headers cyan
/// and file headers bold, when colour is on; for a person to read
/// ([`for_eyes`]), its file lines shown escaped first, so the colours wrap
/// text without control characters.
pub fn diff(text: &str) -> String {
    if for_eyes() {
        let (shown, escaped) = escape_patch(text);
        if escaped {
            ESCAPED.store(true, Ordering::Relaxed);
        }
        return diff_if(color(), &shown);
    }
    diff_if(color(), text)
}

fn diff_if(on: bool, text: &str) -> String {
    if !on {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    for line in text.split_inclusive('\n') {
        let (body, end) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        let style = if body.starts_with("+++ ") || body.starts_with("--- ") {
            Some(Style::Bold)
        } else if body.starts_with("@@") {
            Some(Style::Cyan)
        } else if body.starts_with('+') {
            Some(Style::Green)
        } else if body.starts_with('-') {
            Some(Style::Red)
        } else {
            None
        };
        match style {
            Some(s) => out.push_str(&paint_if(true, body, s)),
            None => out.push_str(body),
        }
        out.push_str(end);
    }
    out
}

/// The status letter of `leep status` and `leep show`, coloured.
pub fn letter(c: char) -> String {
    let style = match c {
        'A' => Style::Green,
        'M' => Style::Yellow,
        _ => Style::Red,
    };
    paint(&c.to_string(), style)
}

/// The pager to use: `LEEP_PAGER`, then `PAGER`, then `less`. An empty value
/// or `cat` means none.
pub fn pager_command(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    let cmd = var("LEEP_PAGER")
        .or_else(|| var("PAGER"))
        .unwrap_or_else(|| "less".into());
    let cmd = cmd.trim().to_string();
    (!cmd.is_empty() && cmd != "cat").then_some(cmd)
}

/// Write the output of `log`, `diff` or `show`: through a pager when stdout
/// is a terminal and not `json`, else straight to stdout. A pager quit
/// early (`q`) is not an error; a closed pipe (`| head`) exits 141, as every
/// other command's output does (`leep_core::stdout`).
pub fn page(text: &str, json: bool) -> crate::error::Result<()> {
    if !json && std::io::stdout().is_terminal() {
        if let Some(cmd) = pager_command(|k| std::env::var(k).ok()) {
            if spawn_pager(&cmd, text) {
                return Ok(());
            }
        }
    }
    Ok(leep_core::stdout::write_all(text.as_bytes())?)
}

/// Run `cmd` through the shell with `text` on its stdin and wait for it.
/// `false` if it could not start, so the caller prints directly.
#[cfg(unix)]
fn spawn_pager(cmd: &str, text: &str) -> bool {
    let mut c = std::process::Command::new("sh");
    c.arg("-c").arg(cmd).stdin(std::process::Stdio::piped());
    // Quit at once on a short page, keep colours, leave the screen alone.
    if std::env::var_os("LESS").is_none() {
        c.env("LESS", "FRX");
    }
    let Ok(mut child) = c.spawn() else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        // A pager quit early closes the pipe; that is fine.
        let _ = stdin.write_all(text.as_bytes());
    }
    let _ = child.wait();
    true
}

#[cfg(not(unix))]
fn spawn_pager(_cmd: &str, _text: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn colour_follows_the_flag_then_the_environment_then_the_terminal() {
        use ColorChoice::*;
        type Vars = &'static [(&'static str, &'static str)];
        let cases: &[(ColorChoice, bool, Vars, bool)] = &[
            (Auto, true, &[], true),
            (Auto, false, &[], false),
            (Auto, true, &[("NO_COLOR", "1")], false),
            (Auto, true, &[("NO_COLOR", "")], true),
            (Auto, false, &[("CLICOLOR_FORCE", "1")], true),
            (Auto, false, &[("CLICOLOR_FORCE", "0")], false),
            (
                Auto,
                false,
                &[("CLICOLOR_FORCE", "1"), ("NO_COLOR", "1")],
                false,
            ),
            (Auto, true, &[("CLICOLOR", "0")], false),
            (Auto, true, &[("TERM", "dumb")], false),
            (Always, false, &[("NO_COLOR", "1")], true),
            (Never, true, &[("CLICOLOR_FORCE", "1")], false),
        ];
        for (choice, tty, vars, want) in cases {
            assert_eq!(
                decide_color(*choice, *tty, env(vars)),
                *want,
                "{choice:?} tty={tty} {vars:?}"
            );
        }
    }

    #[test]
    fn diff_colouring_wraps_whole_lines_only_when_on() {
        let d = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n same\n";
        assert_eq!(diff_if(false, d), d);
        let c = diff_if(true, d);
        assert!(c.contains("\x1b[31m-old\x1b[0m\n"), "{c:?}");
        assert!(c.contains("\x1b[32m+new\x1b[0m\n"), "{c:?}");
        assert!(c.contains("\x1b[1m--- a/x\x1b[0m\n"), "{c:?}");
        assert!(c.ends_with(" same\n"));
        assert!(!paint("x", Style::Red).contains('\x1b'), "off unless init");
    }

    #[test]
    fn a_patch_shows_its_file_lines_escaped_and_its_markers_whole() {
        let patch = "diff --git a/x b/x\n--- a/x\n+++ b/x\n\
                     @@ -1,2 +1,3 @@\n \u{feff}one\r\n-\u{1b}[2Jtwo\n+t\rwo\n+\u{202e}three\n\
                     \\ No newline at end of file\n";
        let (shown, escaped) = escape_patch(patch);
        assert!(escaped);
        assert_eq!(
            shown,
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,2 +1,3 @@\n \u{feff}one\r\n\
             -\\u{1b}[2Jtwo\n+t\\rwo\n+\\u{202e}three\n\\ No newline at end of file\n"
        );
        // A byte order mark past line 1 is shown; the line count holds
        // across hunks.
        let later = "@@ -5 +5 @@\n-\u{feff}a\n+b\n@@ -1,0 +1 @@\n+\u{feff}c\n";
        assert_eq!(
            escape_patch(later).0,
            "@@ -5 +5 @@\n-\\u{feff}a\n+b\n@@ -1,0 +1 @@\n+\u{feff}c\n"
        );
        let plain = "@@ -1 +1 @@\n-a\tb\n+a b\r\n";
        assert_eq!(escape_patch(plain), (plain.to_string(), false));
        assert_eq!(hunk_numbers("@@ -3,4 +5 @@ fn x"), Some((3, 4, 5, 1)));
        assert_eq!(hunk_numbers("@@ x"), None);
    }

    #[test]
    fn a_file_shows_a_byte_order_mark_only_at_its_start() {
        assert_eq!(
            escape_text("\u{feff}a\n\u{feff}b\u{7}\n"),
            ("\u{feff}a\n\\u{feff}b\\u{7}\n".to_string(), true)
        );
        assert!(!escape_text("a\r\nb").1);
    }

    #[test]
    fn pager_comes_from_leep_pager_then_pager_then_less() {
        assert_eq!(pager_command(env(&[])).as_deref(), Some("less"));
        assert_eq!(
            pager_command(env(&[("PAGER", "more")])).as_deref(),
            Some("more")
        );
        assert_eq!(
            pager_command(env(&[("PAGER", "more"), ("LEEP_PAGER", "less -S")])).as_deref(),
            Some("less -S")
        );
        assert_eq!(pager_command(env(&[("LEEP_PAGER", "")])), None);
        assert_eq!(pager_command(env(&[("PAGER", "cat")])), None);
    }
}

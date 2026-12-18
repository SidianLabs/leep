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
//! Text before the first file block (mail headers, a commit message, a
//! diffstat) is skipped. Applying never guesses: a hunk applies where its
//! old lines match exactly, at its line or the nearest other place, and
//! otherwise becomes a conflict with both versions in markers.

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
    /// Where the block starts in the patch (1-based line), for errors.
    pub line: usize,
    /// Seen `---`/`+++` or a hunk: later headers start a new file.
    has_body: bool,
}

impl FilePatch {
    /// The path named in messages: the new one, else the old.
    pub fn path(&self) -> &str {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or("?")
    }

    pub fn is_rename(&self) -> bool {
        matches!((&self.old_path, &self.new_path), (Some(a), Some(b)) if a != b)
    }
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

fn kind_of_mode(mode: &str) -> Option<FileKind> {
    match mode.trim() {
        "100644" | "100664" => Some(FileKind::Regular),
        "100755" => Some(FileKind::Executable),
        "120000" => Some(FileKind::Symlink),
        _ => None,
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

fn bad(line: usize, what: impl std::fmt::Display) -> CliError {
    CliError::user(format!("patch line {line}: {what}"))
}

/// A `---`/`+++` path: `None` for `/dev/null`, else without its `a/` or
/// `b/` and anything after a tab (a timestamp); a quoted git path is
/// unquoted.
fn header_path(raw: &str, prefix: &str) -> Option<String> {
    let raw = raw.split('\t').next().unwrap_or(raw).trim_end_matches('\r');
    if raw == "/dev/null" {
        return None;
    }
    let raw = unquote(raw);
    Some(raw.strip_prefix(prefix).map(str::to_string).unwrap_or(raw))
}

/// git quotes a path with unusual bytes in C style.
fn unquote(s: &str) -> String {
    let Some(inner) = s.strip_prefix('"').and_then(|r| r.strip_suffix('"')) else {
        return s.to_string();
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
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                d @ b'0'..=b'7' if i + 2 < b.len() => {
                    let oct = &inner[i..i + 3];
                    out.push(u8::from_str_radix(oct, 8).unwrap_or(d));
                    i += 2;
                }
                c => out.push(c),
            }
        } else {
            out.push(b[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `@@ -a,b +c,d @@`: (a, b, d). A missing count is 1.
fn hunk_header(line: &str) -> Option<(usize, usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (ranges, _) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let range = |r: &str| -> Option<(usize, usize)> {
        match r.split_once(',') {
            Some((s, n)) => Some((s.parse().ok()?, n.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let (a, b) = range(old)?;
    let (_, d) = range(new)?;
    Some((a, b, d))
}

/// Parse every file block of `text`.
pub fn parse(text: &str) -> Result<Vec<FilePatch>> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out: Vec<FilePatch> = Vec::new();
    // Whether the last block may still take header lines.
    let mut open = false;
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
        if let Some(rest) = line.strip_prefix("diff --git ") {
            start(&mut out, n);
            open = true;
            // Paths with spaces are ambiguous here; `---`/`+++` or
            // `rename` lines, when present, replace these.
            if let Some((a, b)) = rest.split_once(" b/") {
                let p = out.last_mut().unwrap();
                p.old_path = header_path(a, "a/");
                p.new_path = Some(unquote(b));
            }
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("renamed: ") {
            // leep: `renamed: A -> B (N%)`.
            let body = rest.rsplit_once(" (").map_or(rest, |(b, _)| b);
            let (a, b) = body
                .split_once(" -> ")
                .ok_or_else(|| bad(n, "a `renamed:` line without ` -> `"))?;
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
            let reuse = open
                && out
                    .last()
                    .is_some_and(|p| !p.has_body && p.new_path.as_deref() == Some(path));
            if !reuse {
                start(&mut out, n);
                let p = out.last_mut().unwrap();
                p.old_path = Some(path.to_string());
                p.new_path = Some(path.to_string());
            }
            open = true;
            let p = out.last_mut().unwrap();
            p.old_kind = kind_of_name(o);
            p.new_kind = kind_of_name(k);
            if p.new_kind.is_none() {
                return Err(bad(n, format!("unknown file kind `{k}`")));
            }
            i += 1;
            continue;
        }
        // Extended header lines belong to the open block.
        let header = |prefix: &str| line.strip_prefix(prefix).filter(|_| open);
        if let Some(m) = header("new file mode ") {
            let p = out.last_mut().unwrap();
            p.old_path = None;
            p.new_kind = kind_of_mode(m);
            i += 1;
            continue;
        }
        if let Some(m) = header("deleted file mode ") {
            let p = out.last_mut().unwrap();
            p.new_path = None;
            p.old_kind = kind_of_mode(m);
            i += 1;
            continue;
        }
        if let Some(m) = header("old mode ") {
            out.last_mut().unwrap().old_kind = kind_of_mode(m);
            i += 1;
            continue;
        }
        if let Some(m) = header("new mode ") {
            out.last_mut().unwrap().new_kind = kind_of_mode(m);
            i += 1;
            continue;
        }
        if let Some(a) = header("rename from ") {
            out.last_mut().unwrap().old_path = Some(unquote(a));
            i += 1;
            continue;
        }
        if let Some(b) = header("rename to ") {
            out.last_mut().unwrap().new_path = Some(unquote(b));
            i += 1;
            continue;
        }
        if header("copy from ").is_some() || header("copy to ").is_some() {
            return Err(bad(
                n,
                "copies are not supported; make the patch without copy detection",
            ));
        }
        if header("similarity index ").is_some()
            || header("dissimilarity index ").is_some()
            || header("index ").is_some()
        {
            i += 1;
            continue;
        }
        if line.starts_with("--- ") && lines.get(i + 1).is_some_and(|l| l.starts_with("+++ ")) {
            let old = header_path(&line[4..], "a/");
            let next = lines[i + 1].trim_end_matches('\n');
            let new = header_path(&next[4..], "b/");
            let reuse = open && out.last().is_some_and(|p| !p.has_body);
            if !reuse {
                start(&mut out, n);
            }
            let p = out.last_mut().unwrap();
            p.old_path = old;
            p.new_path = new;
            p.has_body = true;
            open = true;
            i += 2;
            continue;
        }
        if line.starts_with("@@ -") && open {
            let (a, b, d) = hunk_header(line).ok_or_else(|| bad(n, "a bad hunk header"))?;
            let p = out.last_mut().unwrap();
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
            while i < lines.len() && (left_old > 0 || left_new > 0) {
                let l = lines[i];
                let body = l.get(1..).unwrap_or("");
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
                        no_newline(&mut hunk, last);
                    }
                    _ => return Err(bad(i + 1, format!("the hunk at line {n} ends early"))),
                }
                i += 1;
            }
            if left_old > 0 || left_new > 0 {
                return Err(bad(n, "the hunk ends early"));
            }
            // A `\ No newline` right after the last line of the hunk.
            if lines.get(i).is_some_and(|l| l.starts_with('\\')) {
                no_newline(&mut hunk, last);
                i += 1;
            }
            p.hunks.push(hunk);
            continue;
        }
        // A block with no content yet (headers, `---`/`+++`) takes it.
        let header_only = open
            && out.last().is_some_and(|p| {
                p.hunks.is_empty() && p.binary.is_none() && !p.binary_without_content
            });
        if line.starts_with("Binary files ") && line.ends_with(" differ") && header_only {
            let p = out.last_mut().unwrap();
            p.has_body = true;
            p.binary_without_content = true;
            // leep's form names the paths here; take them when none are set.
            if let Some((a, b)) =
                line["Binary files ".len()..line.len() - " differ".len()].split_once(" and ")
            {
                if p.old_path.is_none() && p.new_path.is_none() {
                    p.old_path = header_path(a, "a/");
                    p.new_path = header_path(b, "b/");
                }
            }
            i += 1;
            continue;
        }
        if line.starts_with("Binary files ") && line.ends_with(" differ") {
            // leep without a `---` header first.
            let body = &line["Binary files ".len()..line.len() - " differ".len()];
            start(&mut out, n);
            open = true;
            let p = out.last_mut().unwrap();
            if let Some((a, b)) = body.split_once(" and ") {
                p.old_path = header_path(a, "a/");
                p.new_path = header_path(b, "b/");
            }
            p.has_body = true;
            p.binary_without_content = true;
            i += 1;
            continue;
        }
        if line == "GIT binary patch" && open {
            i += 1;
            let (forward, next) = binary_hunk(&lines, i)?;
            i = next;
            let (reverse, next) = match lines.get(i) {
                Some(l) if l.starts_with("literal ") || l.starts_with("delta ") => {
                    let (r, next) = binary_hunk(&lines, i)?;
                    (Some(r), next)
                }
                _ => (None, i),
            };
            i = next;
            let p = out.last_mut().unwrap();
            p.has_body = true;
            p.binary_without_content = false;
            p.binary = Some(Binary { forward, reverse });
            continue;
        }
        // Anything else ends the header part of a block (mail text, a
        // `-- ` signature, the next commit's message).
        if !line.is_empty() && open && out.last().is_some_and(|p| p.has_body) {
            open = false;
        }
        i += 1;
    }
    for p in &out {
        if p.old_path.is_none() && p.new_path.is_none() {
            return Err(bad(p.line, "a file block names no path"));
        }
    }
    Ok(out)
}

/// Strip the line ending of the side(s) the last hunk line went to.
fn no_newline(hunk: &mut Hunk, last: (bool, bool)) {
    let strip = |v: &mut Vec<String>| {
        if let Some(l) = v.last_mut() {
            if l.ends_with('\n') {
                l.pop();
                if l.ends_with('\r') {
                    l.pop();
                }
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

/// A `literal N` or `delta N` block from line `i`: base85 lines up to a
/// blank one, zlib inside. Returns the block and the line after it.
fn binary_hunk(lines: &[&str], mut i: usize) -> Result<(BinaryHunk, usize)> {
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
    let mut data = Vec::with_capacity(size);
    flate2::read::ZlibDecoder::new(&packed[..])
        .read_to_end(&mut data)
        .map_err(|e| bad(at, format!("binary data does not inflate: {e}")))?;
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
    let mut v: usize = 0;
    let mut shift = 0;
    loop {
        let b = *d.get(*at).ok_or("a delta ends inside its header")?;
        *at += 1;
        v |= ((b & 0x7f) as usize) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            return Ok(v);
        }
        if shift > 56 {
            return Err("a delta header out of range".into());
        }
    }
}

/// Apply a git delta to `base`.
pub fn apply_delta(base: &[u8], delta: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let mut at = 0;
    let src = varint(delta, &mut at)?;
    if src != base.len() {
        return Err(format!(
            "the delta is against {src} bytes, the file has {}",
            base.len()
        ));
    }
    let dst = varint(delta, &mut at)?;
    let mut out = Vec::with_capacity(dst);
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
            out.extend_from_slice(piece);
        } else if op != 0 {
            let n = op as usize;
            let piece = delta
                .get(at..at + n)
                .ok_or("a delta ends inside an insert")?;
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
    Moved(isize),
    /// Not found: written between conflict markers.
    Conflict,
}

/// The marker labels `leep apply` writes.
pub const WORKING: &str = "working copy";
pub const PATCH_BEFORE: &str = "patch (before)";
pub const PATCH_AFTER: &str = "patch (after)";

/// Apply `hunks` to `text` (lines with their endings). A hunk applies
/// where its old lines match exactly, at its line or the nearest place
/// after the previous hunk; one that matches nowhere is written as a
/// conflict: what is there now, what the patch expected, what it wants.
pub fn apply_text(text: &str, hunks: &[Hunk]) -> (String, Vec<Fit>) {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::with_capacity(text.len());
    let mut fits = Vec::with_capacity(hunks.len());
    let mut cursor = 0usize;
    // How far the previous hunks moved, so the next is looked for there.
    let mut drift: isize = 0;
    for h in hunks {
        let want = (h.old_start.max(1) as isize - 1 + drift).max(cursor as isize) as usize;
        // An empty old side (an insertion at a line) matches anywhere: it
        // goes after line `old_start`, as unified diffs number it.
        let want = if h.old.is_empty() {
            ((h.old_start as isize + drift).max(cursor as isize) as usize).min(lines.len())
        } else {
            want
        };
        let found = find(&lines, &h.old, cursor, want);
        match found {
            Some(at) => {
                for l in &lines[cursor..at] {
                    out.push_str(l);
                }
                for l in &h.new {
                    out.push_str(l);
                }
                let moved = at as isize - want as isize;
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
                let at = closest(&lines, &h.old, cursor, want).unwrap_or(want.min(lines.len()));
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
/// line (at least one), the nearest to `want` among equals.
fn closest(lines: &[&str], old: &[String], from: usize, want: usize) -> Option<usize> {
    let last = lines.len().checked_sub(old.len().max(1))?;
    let mut best: Option<(usize, usize, usize)> = None; // (score, distance, at)
    for at in from..=last {
        let score = old.iter().zip(&lines[at..]).filter(|(a, b)| a == b).count();
        let dist = at.abs_diff(want);
        if score > 0 && best.is_none_or(|(s, d, _)| score > s || (score == s && dist < d)) {
            best = Some((score, dist, at));
        }
    }
    best.map(|(_, _, at)| at)
}

/// The place nearest `want` at or after `from` where `old` matches.
fn find(lines: &[&str], old: &[String], from: usize, want: usize) -> Option<usize> {
    if old.is_empty() {
        return Some(want.clamp(from, lines.len()));
    }
    let last = lines.len().checked_sub(old.len())?;
    if from > last {
        return None;
    }
    let matches = |at: usize| old.iter().zip(&lines[at..]).all(|(a, b)| a == b);
    let want = want.clamp(from, last);
    for d in 0..=(last - from) {
        let up = want.checked_add(d).filter(|&a| a <= last);
        let down = want.checked_sub(d).filter(|&a| a >= from);
        if let Some(a) = down.filter(|&a| matches(a)) {
            return Some(a);
        }
        if let Some(a) = up.filter(|&a| matches(a)) {
            return Some(a);
        }
        if up.is_none() && down.is_none() {
            break;
        }
    }
    None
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

    fn one(text: &str) -> FilePatch {
        let mut v = parse(text).unwrap();
        assert_eq!(v.len(), 1, "{v:?}");
        v.remove(0)
    }

    #[test]
    fn reads_a_leep_diff_with_a_rename_and_a_mode_change() {
        let text = "renamed: a.txt -> b.txt (80%)\n--- a/a.txt\n+++ b/b.txt\n@@ -1,2 +1,2 @@\n x\n-y\n+z\nmode change run.sh: regular -> executable\n";
        let v = parse(text).unwrap();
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
        let v =
            parse("mode change s: regular -> executable\n--- a/s\n+++ b/s\n@@ -1 +1 @@\n-a\n+b\n")
                .unwrap();
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].new_kind, Some(FileKind::Executable));
        assert_eq!(v[0].hunks.len(), 1);
    }

    #[test]
    fn reads_a_git_mail_with_new_deleted_and_renamed_files() {
        let text = "From abc Mon Sep 17 00:00:00 2001\nSubject: [PATCH] x\n\nwhy\n---\n a | 2 +-\n 1 file changed\n\n\
diff --git a/new.sh b/new.sh\nnew file mode 100755\nindex 0000000..e69de29\n--- /dev/null\n+++ b/new.sh\n@@ -0,0 +1 @@\n+echo\n\
diff --git a/old b/old\ndeleted file mode 100644\nindex 1..0\n--- a/old\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n\
diff --git a/x y b/z\nsimilarity index 100%\nrename from x y\nrename to z\n-- \n2.40.0\n";
        let v = parse(text).unwrap();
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
        let (t, fits) = apply_text("a", &p.hunks);
        assert_eq!((t.as_str(), fits), ("a\n", vec![Fit::Exact]));
    }

    #[test]
    fn hunks_apply_where_they_fit_and_conflict_where_they_do_not() {
        let p = one("--- a/f\n+++ b/f\n@@ -2,2 +2,2 @@\n b\n-c\n+C\n@@ -6,1 +6,1 @@\n-f\n+F\n");
        // Two lines added on top: the first hunk moves by 2.
        let (t, fits) = apply_text("0\n0\na\nb\nc\nd\ne\nx\n", &p.hunks);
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
        let (t, fits) = apply_text("a\nb\n", &p.hunks);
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
        assert_eq!(apply_delta(b"abcde", &delta).unwrap(), b"abcXYde");
        assert!(apply_delta(b"abcd", &delta).is_err());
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
        let v = parse("--- a/t\n+++ b/t\n@@ -1 +1 @@\n-a\n+b\nBinary files a/i and b/i differ\n")
            .unwrap();
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(!v[0].binary_without_content);
        assert!(v[1].binary_without_content && v[1].path() == "i");
    }

    #[test]
    fn a_short_hunk_is_an_error() {
        assert!(parse("--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n a\n").is_err());
    }
}

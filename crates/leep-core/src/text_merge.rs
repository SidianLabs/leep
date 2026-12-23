//! The line-based three-way text merge: diffy's diff3 merge with one
//! refinement. It lives here, below the server's merge (leep-derive's
//! `text_merge`, which prices and schedules it) and the CLI's model of that
//! merge (`leep-cli`'s `stacked`), so both run the same function and agree
//! byte for byte.
//!
//! diffy groups changes that overlap or touch into one region, and clears a
//! region only when a side equals the base or both sides are equal over the
//! whole region. When both sides made the same edit and one of them also
//! changed a line next to it, the region is reported as a conflict though
//! nothing in it is disputed (both sides fixed line 2 the same way; one also
//! fixed line 3). Each conflict region is therefore merged again, line by
//! line: a change both sides made identically counts once, and the region
//! is clean when what is left of the two sides' changes neither overlaps nor
//! touches. Otherwise the region stays a conflict exactly as diffy wrote it.
//! A clean diffy merge is returned unchanged.
//!
//! The refinement is deterministic, bounded by [`MAX_REFINE_LINES`] per
//! region, and only runs on texts whose every line ends in a newline, so
//! marker lines never share a line with content. It is not priced: a caller
//! that merges texts it did not choose prices them first (leep-derive's
//! `MergeWork`, ADR 0122).

use std::collections::{HashMap, HashSet};

use diffy::{ConflictStyle, MergeOptions};
use similar::{capture_diff_slices, Algorithm, DiffOp};

/// Most lines (base, ours and theirs together) a conflict region may have
/// to be merged again line by line. Larger regions stay as diffy left them.
pub const MAX_REFINE_LINES: usize = 20_000;

/// diffy's default marker length, what `/v1` conflict texts use.
pub const DEFAULT_MARKER_LEN: usize = 7;

/// Longest run of one marker character (`<`, `|`, `=`, `>`) at the start of
/// a line of any of `texts`.
pub fn longest_marker_run(texts: &[&str]) -> usize {
    let mut run = 0;
    for line in texts.iter().flat_map(|t| t.lines()) {
        for c in ['<', '|', '=', '>'] {
            run = run.max(line.chars().take_while(|&x| x == c).count());
        }
    }
    run
}

/// Numbers lines so that equal lines, and only those, have equal numbers.
#[derive(Default)]
pub struct LineIds<'a>(HashMap<&'a str, u32>);

impl<'a> LineIds<'a> {
    pub fn id(&mut self, line: &'a str) -> u32 {
        let next = self.0.len() as u32;
        *self.0.entry(line).or_insert(next)
    }

    pub fn of(&mut self, text: &'a str) -> Vec<u32> {
        text.split_inclusive('\n').map(|l| self.id(l)).collect()
    }

    pub fn of_lines(&mut self, lines: &[&'a str]) -> Vec<u32> {
        lines.iter().map(|l| self.id(l)).collect()
    }
}

fn options(marker_len: usize) -> MergeOptions {
    let mut o = MergeOptions::new();
    o.set_conflict_style(ConflictStyle::Diff3)
        .set_conflict_marker_length(marker_len);
    o
}

/// Merge `ours` and `theirs`, both changed from `base`: the merged text, or
/// the text with diff3 conflict markers `marker_len` characters long
/// (`<<<<<<< ours`, `||||||| original`, `=======`, `>>>>>>> theirs`).
/// Regions the line-by-line pass resolves are merged in the marked text
/// too, so it shows only real conflicts.
pub fn merge(base: &str, ours: &str, theirs: &str, marker_len: usize) -> Result<String, String> {
    let texts = [base, ours, theirs];
    let whole_lines = texts.iter().all(|t| t.is_empty() || t.ends_with('\n'));
    // Markers longer than any run in the texts parse unambiguously.
    let len = if whole_lines {
        marker_len.max(longest_marker_run(&texts) + 1)
    } else {
        marker_len
    };
    let marked = match options(len).merge(base, ours, theirs) {
        Ok(m) => return Ok(m),
        Err(marked) => marked,
    };
    let regions = if whole_lines {
        parse(&marked, len)
    } else {
        None
    };
    let Some(regions) = regions else {
        return Err(if len == marker_len {
            marked
        } else {
            options(marker_len)
                .merge(base, ours, theirs)
                .expect_err("the same merge conflicts at any marker length")
        });
    };
    let mut out = String::with_capacity(marked.len());
    let mut conflicted = false;
    for r in regions {
        match r {
            Region::Clean(s) => out.push_str(s),
            Region::Conflict { ours, base, theirs } => match refine(&base, &ours, &theirs) {
                Some(lines) => lines.iter().for_each(|l| out.push_str(l)),
                None => {
                    conflicted = true;
                    write_conflict(&mut out, marker_len, &ours, &base, &theirs);
                }
            },
        }
    }
    if conflicted {
        Err(out)
    } else {
        Ok(out)
    }
}

enum Region<'a> {
    Clean(&'a str),
    Conflict {
        ours: Vec<&'a str>,
        base: Vec<&'a str>,
        theirs: Vec<&'a str>,
    },
}

/// diffy's diff3 output, split into clean lines and conflict regions.
/// `None` if it does not have the expected shape.
fn parse(marked: &str, len: usize) -> Option<Vec<Region<'_>>> {
    let marker = |c: char, label: &str| {
        let mut m = c.to_string().repeat(len);
        if !label.is_empty() {
            m.push(' ');
            m.push_str(label);
        }
        m.push('\n');
        m
    };
    let (open, mid, sep, close) = (
        marker('<', "ours"),
        marker('|', "original"),
        marker('=', ""),
        marker('>', "theirs"),
    );
    #[derive(PartialEq)]
    enum At {
        Out,
        Ours,
        Base,
        Theirs,
    }
    let mut out = Vec::new();
    let (mut o, mut b, mut t) = (Vec::new(), Vec::new(), Vec::new());
    let mut at = At::Out;
    for line in marked.split_inclusive('\n') {
        at = match at {
            At::Out if line == open => At::Ours,
            At::Out => {
                out.push(Region::Clean(line));
                At::Out
            }
            At::Ours if line == mid => At::Base,
            At::Ours => {
                o.push(line);
                At::Ours
            }
            At::Base if line == sep => At::Theirs,
            At::Base => {
                b.push(line);
                At::Base
            }
            At::Theirs if line == close => {
                out.push(Region::Conflict {
                    ours: std::mem::take(&mut o),
                    base: std::mem::take(&mut b),
                    theirs: std::mem::take(&mut t),
                });
                At::Out
            }
            At::Theirs => {
                t.push(line);
                At::Theirs
            }
        };
    }
    (at == At::Out).then_some(out)
}

/// The conflict region as diffy writes it in diff3 style.
fn write_conflict(out: &mut String, len: usize, ours: &[&str], base: &[&str], theirs: &[&str]) {
    let marker = |out: &mut String, c: char, label: &str| {
        out.extend(std::iter::repeat_n(c, len));
        if !label.is_empty() {
            out.push(' ');
            out.push_str(label);
        }
        out.push('\n');
    };
    marker(out, '<', "ours");
    ours.iter().for_each(|l| out.push_str(l));
    marker(out, '|', "original");
    base.iter().for_each(|l| out.push_str(l));
    marker(out, '=', "");
    theirs.iter().for_each(|l| out.push_str(l));
    marker(out, '>', "theirs");
}

/// One side's change to the base: lines `start..end` of the base become
/// `lines`. An insertion has `start == end`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Hunk<'a> {
    start: usize,
    end: usize,
    lines: Vec<&'a str>,
}

/// `side`'s changes to `base`. A replacement of n lines by n lines is split
/// into n one-line changes, so an edit both sides made to one of the lines
/// is recognised as the same change. The lines are compared by number:
/// comparing long lines that differ only at the end would cost their length
/// every time.
fn hunks<'a>(base: &[&'a str], side: &[&'a str]) -> Vec<Hunk<'a>> {
    let mut ids = LineIds::default();
    let (base_ids, side_ids) = (ids.of_lines(base), ids.of_lines(side));
    let mut out = Vec::new();
    for op in capture_diff_slices(Algorithm::Myers, &base_ids, &side_ids) {
        match op {
            DiffOp::Equal { .. } => {}
            DiffOp::Delete {
                old_index, old_len, ..
            } => out.push(Hunk {
                start: old_index,
                end: old_index + old_len,
                lines: Vec::new(),
            }),
            DiffOp::Insert {
                old_index,
                new_index,
                new_len,
            } => out.push(Hunk {
                start: old_index,
                end: old_index,
                lines: side[new_index..new_index + new_len].to_vec(),
            }),
            DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                new_len,
            } if old_len == new_len => {
                for i in 0..old_len {
                    out.push(Hunk {
                        start: old_index + i,
                        end: old_index + i + 1,
                        lines: vec![side[new_index + i]],
                    });
                }
            }
            DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                new_len,
            } => out.push(Hunk {
                start: old_index,
                end: old_index + old_len,
                lines: side[new_index..new_index + new_len].to_vec(),
            }),
        }
    }
    out
}

/// The region merged line by line, or `None` if the sides' changes still
/// overlap or touch once the changes they share are set aside.
fn refine<'a>(base: &[&'a str], ours: &[&'a str], theirs: &[&'a str]) -> Option<Vec<&'a str>> {
    if base.len() + ours.len() + theirs.len() > MAX_REFINE_LINES {
        return None;
    }
    let (o, t) = (hunks(base, ours), hunks(base, theirs));
    let in_t: HashSet<&Hunk> = t.iter().collect();
    let (shared, only_o): (Vec<&Hunk>, Vec<&Hunk>) = o.iter().partition(|h| in_t.contains(h));
    let in_both: HashSet<&Hunk> = shared.iter().copied().collect();
    let only_t: Vec<&Hunk> = t.iter().filter(|h| !in_both.contains(h)).collect();
    // Touching counts as a conflict, as in diffy and git: changes on
    // adjacent lines may depend on each other. Each side's hunks are in
    // order and apart, so one pass over both finds any that meet.
    let (mut i, mut j) = (0, 0);
    while let (Some(a), Some(b)) = (only_o.get(i), only_t.get(j)) {
        if a.end < b.start {
            i += 1;
        } else if b.end < a.start {
            j += 1;
        } else {
            return None;
        }
    }
    let mut all: Vec<&Hunk> = shared.into_iter().chain(only_o).chain(only_t).collect();
    // An insertion before a change that starts at the same line; hunks of
    // one side never overlap, and the sides' leftovers are apart.
    all.sort_by_key(|h| (h.start, h.end));
    let mut out = Vec::with_capacity(ours.len().max(theirs.len()));
    let mut at = 0;
    for h in all {
        if h.start < at {
            return None;
        }
        out.extend_from_slice(&base[at..h.start]);
        out.extend_from_slice(&h.lines);
        at = h.end;
    }
    out.extend_from_slice(&base[at..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xorshift(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    /// [`refine`] as it was before it was made linear in the changes.
    fn refine_by_pairs<'a>(
        base: &[&'a str],
        ours: &[&'a str],
        theirs: &[&'a str],
    ) -> Option<Vec<&'a str>> {
        let (o, t) = (hunks(base, ours), hunks(base, theirs));
        let shared: Vec<&Hunk> = o.iter().filter(|h| t.contains(h)).collect();
        let only_o: Vec<&Hunk> = o.iter().filter(|h| !shared.contains(h)).collect();
        let only_t: Vec<&Hunk> = t.iter().filter(|h| !shared.contains(h)).collect();
        let clash = |a: &Hunk, b: &Hunk| a.start <= b.end && b.start <= a.end;
        if only_o.iter().any(|a| only_t.iter().any(|b| clash(a, b))) {
            return None;
        }
        let mut all: Vec<&Hunk> = shared.into_iter().chain(only_o).chain(only_t).collect();
        all.sort_by_key(|h| (h.start, h.end));
        let (mut out, mut at) = (Vec::new(), 0);
        for h in all {
            if h.start < at {
                return None;
            }
            out.extend_from_slice(&base[at..h.start]);
            out.extend_from_slice(&h.lines);
            at = h.end;
        }
        out.extend_from_slice(&base[at..]);
        Some(out)
    }

    #[test]
    fn refining_finds_what_comparing_every_pair_does() {
        const LINES: [&str; 5] = ["a\n", "b\n", "c\n", "d\n", "e\n"];
        let mut s = 0x2545_f491_4f6c_dd1d;
        let mut clean = 0;
        for _ in 0..20_000 {
            let n = xorshift(&mut s) as usize % 12;
            let base: Vec<&str> = (0..n)
                .map(|_| LINES[xorshift(&mut s) as usize % 5])
                .collect();
            let mut side = |shared: &[&'static str]| {
                let mut v = shared.to_vec();
                for _ in 0..xorshift(&mut s) % 3 {
                    let at = xorshift(&mut s) as usize % (v.len() + 1);
                    let line = LINES[xorshift(&mut s) as usize % 5];
                    match xorshift(&mut s) % 3 {
                        0 => v.insert(at, line),
                        1 if at < v.len() => v[at] = line,
                        _ if at < v.len() => drop(v.remove(at)),
                        _ => {}
                    }
                }
                v
            };
            let both = side(&base);
            let (o, t) = (side(&both), side(&both));
            let got = refine(&base, &o, &t);
            assert_eq!(got, refine_by_pairs(&base, &o, &t), "{base:?} {o:?} {t:?}");
            clean += usize::from(got.is_some());
        }
        assert!((1_000..19_000).contains(&clean), "{clean}");
    }
}

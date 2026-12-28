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
//! that merges texts it did not choose prices them first with
//! [`merge_cost`] (leep-derive's `MergeWork`, ADR 0122; the CLI's check of a
//! stacked branch).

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

/// Most steps one file's merge may cost: at most about 5 seconds of one core,
/// with the pricing. Two sides that each rewrite 11,000 lines into 11,000 others still merge.
pub const MAX_FILE_STEPS: u64 = 1 << 28;

/// Steps it takes to merge the texts, or `None` if more than `limit`.
/// Finding out never takes longer than a merge at the limit.
pub fn merge_cost(base: &str, ours: &str, theirs: &str, limit: u64) -> Option<u64> {
    // Splitting, hashing and copying the text.
    let mut cost = (base.len() + ours.len() + theirs.len()) as u64 / 8;
    if cost > limit {
        return None;
    }
    for side in [ours, theirs] {
        // Only the lines between the ends the texts share are numbered: the
        // search skips those ends too, and most merges are small changes to
        // a long file.
        let (b, s) = differing_lines(base, side);
        let mut ids = LineIds::default();
        let (b, s) = (ids.of(b), ids.of(s));
        cost += diff_cost(&b, &s, limit - cost)?;
    }
    Some(cost)
}

/// `a` and `b` without the lines they both start with, and then without the
/// lines they both end with.
fn differing_lines<'a>(a: &'a str, b: &'a str) -> (&'a str, &'a str) {
    let same = common_prefix(a.as_bytes(), b.as_bytes());
    // A line ends in a newline or at the end of its text.
    let start = if same == a.len() && same == b.len() {
        same
    } else {
        let head = &a.as_bytes()[..same];
        head.iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1)
    };
    let (a, b) = (&a[start..], &b[start..]);
    let same = common_suffix(a.as_bytes(), b.as_bytes());
    let starts_line = |t: &str| {
        let at = t.len() - same;
        at == 0 || t.as_bytes()[at - 1] == b'\n'
    };
    let end = if starts_line(a) && starts_line(b) {
        same
    } else {
        let tail = &a.as_bytes()[a.len() - same..];
        let line = tail.iter().position(|&c| c == b'\n');
        line.map_or(0, |i| same - i - 1)
    };
    (&a[..a.len() - end], &b[..b.len() - end])
}

/// Bytes compared at once: a block is one `memcmp`.
const BLOCK: usize = 64;

/// How many bytes `a` and `b` both start with.
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let blocks = a.chunks_exact(BLOCK).zip(b.chunks_exact(BLOCK));
    let n = BLOCK * blocks.take_while(|(x, y)| x == y).count();
    let rest = a[n..].iter().zip(&b[n..]);
    n + rest.take_while(|(x, y)| x == y).count()
}

/// How many bytes `a` and `b` both end with.
fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    let blocks = a.rchunks_exact(BLOCK).zip(b.rchunks_exact(BLOCK));
    let n = BLOCK * blocks.take_while(|(x, y)| x == y).count();
    let rest = a[..a.len() - n].iter().rev();
    let rest = rest.zip(b[..b.len() - n].iter().rev());
    n + rest.take_while(|(x, y)| x == y).count()
}

/// Steps diffy's Myers diff of `a` and `b` takes, or `None` if more than
/// `limit`. This is its first and dearest search, for the middle of the
/// shortest edit script, without keeping the script. Each halving after it
/// searches for a quarter of the steps twice over, plus runs of equal lines,
/// which the last term covers.
fn diff_cost(a: &[u32], b: &[u32], limit: u64) -> Option<u64> {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[prefix..], &b[prefix..]);
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y);
    let suffix = suffix.count();
    let (a, b) = (&a[..a.len() - suffix], &b[..b.len() - suffix]);
    let (n, m) = (a.len(), b.len());
    if n == 0 || m == 0 {
        return Some(0);
    }
    // At least this many lines are deleted or inserted, and a script of D
    // edits is found after D/2 rounds: most hopeless merges end here.
    if (lines_in_one_only(a, b) / 2).pow(2) > limit {
        return None;
    }
    let delta = n as isize - m as isize;
    let odd = delta & 1 == 1;
    // No search goes past `sqrt(limit)` rounds: round d costs 2(d + 1).
    let rounds = ((n + m).div_ceil(2) + 1).min(limit.isqrt() as usize + 2);
    let mid = rounds as isize + 1;
    let at = |k: isize| (k + mid) as usize;
    // Furthest x reached on each diagonal, from the start and from the end.
    let mut ahead = vec![0usize; 2 * rounds + 3];
    let mut back = ahead.clone();
    let mut cost = 0u64;
    let done = |cost: u64, edits: isize| {
        let runs = (n + m) as u64 * edits as u64 / 128;
        Some(cost + runs).filter(|c| *c <= limit)
    };
    for d in 0..rounds as isize {
        for k in (-d..=d).rev().step_by(2) {
            let x = step(&ahead, at(k), k == -d, k == d);
            let y = (x as isize - k) as usize;
            let run = if x < n && y < m {
                let pairs = a[x..].iter().zip(&b[y..]);
                pairs.take_while(|(p, q)| p == q).count()
            } else {
                0
            };
            cost += run_cost(run);
            ahead[at(k)] = x + run;
            if odd && (k - delta).abs() < d && x + run + back[at(delta - k)] >= n {
                return done(cost, 2 * d - 1);
            }
        }
        for k in (-d..=d).rev().step_by(2) {
            let x = step(&back, at(k), k == -d, k == d);
            let y = (x as isize - k) as usize;
            let run = if x < n && y < m {
                let pairs = a[..n - x].iter().rev().zip(b[..m - y].iter().rev());
                pairs.take_while(|(p, q)| p == q).count()
            } else {
                0
            };
            cost += run_cost(run);
            back[at(k)] = x + run;
            if !odd && (k - delta).abs() <= d && x + run + ahead[at(delta - k)] >= n {
                return done(cost, 2 * d);
            }
        }
        if cost > limit {
            return None;
        }
    }
    None
}

/// How many lines `a` and `b` have that the other lacks, in any order,
/// counting repeats.
fn lines_in_one_only(a: &[u32], b: &[u32]) -> u64 {
    let ids = a.iter().chain(b).max().map_or(0, |&m| m as usize + 1);
    let mut extra = vec![0i64; ids];
    a.iter().for_each(|&l| extra[l as usize] += 1);
    b.iter().for_each(|&l| extra[l as usize] -= 1);
    extra.iter().map(|e| e.unsigned_abs()).sum()
}

/// Where the search enters diagonal `i`: from the neighbour that got
/// further.
fn step(reached: &[usize], i: usize, lowest: bool, highest: bool) -> usize {
    if lowest || (!highest && reached[i - 1] < reached[i + 1]) {
        reached[i + 1]
    } else {
        reached[i - 1] + 1
    }
}

/// One step of the search, and the run of equal lines it follows: starting
/// one costs far more than each line of it.
fn run_cost(run: usize) -> u64 {
    if run == 0 {
        1
    } else {
        8 + run as u64 / 16
    }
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

    /// [`merge_cost`] as it was before it left out the ends the texts share.
    fn cost_of_whole_texts(base: &str, ours: &str, theirs: &str, limit: u64) -> Option<u64> {
        let mut cost = (base.len() + ours.len() + theirs.len()) as u64 / 8;
        if cost > limit {
            return None;
        }
        let mut ids = LineIds::default();
        let (b, o, t) = (ids.of(base), ids.of(ours), ids.of(theirs));
        for side in [&o, &t] {
            cost += diff_cost(&b, side, limit - cost)?;
        }
        Some(cost)
    }

    /// The price is part of what a merge answers (ADR 0122): leaving out
    /// the shared ends must change neither it nor what is refused.
    #[test]
    fn a_merge_costs_what_its_whole_texts_do() {
        // Shared beginnings and ends within a line, inside a character, and
        // across a comparison block; empty lines; no newline at the end.
        let long = "x".repeat(BLOCK);
        let lines = [
            "\n",
            "a\n",
            "ab\n",
            "b\n",
            "\u{e9}\n",
            "\u{e8}\n",
            "\u{129}\n",
            "c",
        ];
        let pick = |s: &mut u64| match xorshift(s) as usize % (lines.len() + 1) {
            8 => format!("{long}{}\n", xorshift(s) % 2),
            i => lines[i].to_string(),
        };
        let mut s = 0x9e37_79b9_7f4a_7c15;
        for round in 0..20_000 {
            let n = xorshift(&mut s) % 14;
            let base: Vec<String> = (0..n).map(|_| pick(&mut s)).collect();
            let mut side = || {
                let mut v = base.clone();
                for _ in 0..xorshift(&mut s) % 4 {
                    let at = xorshift(&mut s) as usize % (v.len() + 1);
                    match xorshift(&mut s) % 3 {
                        0 => v.insert(at, pick(&mut s)),
                        1 if at < v.len() => v[at] = pick(&mut s),
                        _ if at < v.len() => drop(v.remove(at)),
                        _ => {}
                    }
                }
                v.concat()
            };
            let (o, t) = (side(), side());
            let b = base.concat();
            let cost = cost_of_whole_texts(&b, &o, &t, MAX_FILE_STEPS);
            assert_eq!(
                merge_cost(&b, &o, &t, MAX_FILE_STEPS),
                cost,
                "round {round}: {b:?} {o:?} {t:?}"
            );
            let below = cost.expect("small").saturating_sub(1);
            assert_eq!(
                merge_cost(&b, &o, &t, below),
                cost_of_whole_texts(&b, &o, &t, below),
                "round {round} at {below}: {b:?} {o:?} {t:?}"
            );
            // And what is left out are whole lines, as many as there are.
            let (x, y) = differing_lines(&o, &t);
            let (ol, tl): (Vec<&str>, Vec<&str>) = (
                o.split_inclusive('\n').collect(),
                t.split_inclusive('\n').collect(),
            );
            let p = ol.iter().zip(&tl).take_while(|(x, y)| x == y).count();
            let (ol, tl) = (&ol[p..], &tl[p..]);
            let e = ol.iter().rev().zip(tl.iter().rev());
            let e = e.take_while(|(x, y)| x == y).count();
            assert_eq!(
                (x, y),
                (
                    ol[..ol.len() - e].concat().as_str(),
                    tl[..tl.len() - e].concat().as_str()
                ),
                "round {round}: {o:?} {t:?}"
            );
        }
    }

    /// The same, for texts chosen by hand: each price is that of the whole
    /// texts, and the number written here.
    #[test]
    fn named_texts_cost_what_their_whole_texts_do() {
        let (crlf, lf) = ("a\r\nb\r\nc\r\n", "a\nb\nc\n");
        let cases = [
            (8, "CRLF, one line changed", crlf, "x\r\nb\r\nc\r\n", crlf),
            (20, "CRLF against LF", crlf, lf, crlf),
            (36, "CRLF against LF on both sides", crlf, lf, lf),
            (8, "only the last end differs", crlf, "a\r\nb\r\nc\n", crlf),
            (6, "a lone CR ends no line", "a\rb\n", "a\rc\n", "a\rb\n"),
            (0, "nothing at all", "", "", ""),
            (1, "no base", "", lf, "x\ny\n"),
            (6, "ours empty", lf, "", "x\nb\nc\n"),
            (6, "theirs empty", lf, "x\nb\nc\n", ""),
            (0, "both sides empty", lf, "", ""),
            (2, "nobody changed it", lf, lf, lf),
            (
                12,
                "the same change on both sides",
                lf,
                "a\nx\nc\n",
                "a\nx\nc\n",
            ),
            (
                2,
                "the same line added on both sides",
                lf,
                "a\nb\nb\nc\n",
                "a\nb\nb\nc\n",
            ),
        ];
        for (steps, name, b, o, t) in cases {
            let cost = merge_cost(b, o, t, MAX_FILE_STEPS);
            assert_eq!(cost, Some(steps), "{name}");
            assert_eq!(cost, cost_of_whole_texts(b, o, t, MAX_FILE_STEPS), "{name}");
            assert_eq!(merge_cost(b, t, o, MAX_FILE_STEPS), cost, "{name}, swapped");
        }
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

//! The line-based three-way text merge every merge path shares: `merge`,
//! `rebase`, `land` (all through [`crate::Repo`]'s tree merge) and the
//! review carry check (ADR 0089), so a carried verdict and the server's own
//! rebase always agree byte for byte.
//!
//! It is diffy's diff3 merge with one refinement. diffy groups changes that
//! overlap or touch into one region, and clears a region only when a side
//! equals the base or both sides are equal over the whole region. When both
//! sides made the same edit and one of them also changed a line next to it,
//! the region is reported as a conflict though nothing in it is disputed
//! (both sides fixed line 2 the same way; one also fixed line 3). Each
//! conflict region is therefore merged again, line by line: a change both
//! sides made identically counts once, and the region is clean when what is
//! left of the two sides' changes neither overlaps nor touches. Otherwise
//! the region stays a conflict exactly as diffy wrote it. A clean diffy
//! merge is returned unchanged.
//!
//! The refinement is deterministic (no deadline), bounded by
//! [`MAX_REFINE_LINES`] per region, and only runs on texts whose every line
//! ends in a newline, so marker lines never share a line with content.

use diffy::{ConflictStyle, MergeOptions};
use similar::{capture_diff_slices, Algorithm, DiffOp};

/// Most lines (base, ours and theirs together) a conflict region may have
/// to be merged again line by line. Larger regions stay as diffy left them.
pub(crate) const MAX_REFINE_LINES: usize = 20_000;

/// diffy's default marker length, what `/v1` conflict texts use.
pub(crate) const DEFAULT_MARKER_LEN: usize = 7;

/// Longest run of one marker character (`<`, `|`, `=`, `>`) at the start of
/// a line of any of `texts`.
pub(crate) fn longest_marker_run(texts: &[&str]) -> usize {
    let mut run = 0;
    for line in texts.iter().flat_map(|t| t.lines()) {
        for c in ['<', '|', '=', '>'] {
            run = run.max(line.chars().take_while(|&x| x == c).count());
        }
    }
    run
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
pub(crate) fn merge3(
    base: &str,
    ours: &str,
    theirs: &str,
    marker_len: usize,
) -> Result<String, String> {
    let texts = [base, ours, theirs];
    // Markers longer than any run in the texts parse unambiguously.
    let len = marker_len.max(longest_marker_run(&texts) + 1);
    let marked = match options(len).merge(base, ours, theirs) {
        Ok(m) => return Ok(m),
        Err(marked) => marked,
    };
    let whole_lines = texts.iter().all(|t| t.is_empty() || t.ends_with('\n'));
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
#[derive(Clone, Debug, PartialEq, Eq)]
struct Hunk<'a> {
    start: usize,
    end: usize,
    lines: Vec<&'a str>,
}

/// `side`'s changes to `base`. A replacement of n lines by n lines is split
/// into n one-line changes, so an edit both sides made to one of the lines
/// is recognised as the same change.
fn hunks<'a>(base: &[&'a str], side: &[&'a str]) -> Vec<Hunk<'a>> {
    let mut out = Vec::new();
    for op in capture_diff_slices(Algorithm::Myers, base, side) {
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
    let shared: Vec<&Hunk> = o.iter().filter(|h| t.contains(h)).collect();
    let only_o: Vec<&Hunk> = o.iter().filter(|h| !shared.contains(h)).collect();
    let only_t: Vec<&Hunk> = t.iter().filter(|h| !shared.contains(h)).collect();
    // Touching counts as a conflict, as in diffy and git: changes on
    // adjacent lines may depend on each other.
    let clash = |a: &Hunk, b: &Hunk| a.start <= b.end && b.start <= a.end;
    if only_o.iter().any(|a| only_t.iter().any(|b| clash(a, b))) {
        return None;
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

    fn m(base: &str, ours: &str, theirs: &str) -> Result<String, String> {
        merge3(base, ours, theirs, DEFAULT_MARKER_LEN)
    }

    #[test]
    fn a_clean_diffy_merge_is_unchanged() {
        let (b, o, t) = ("1\n2\n3\n4\n5\n", "1x\n2\n3\n4\n5\n", "1\n2\n3\n4\n5x\n");
        assert_eq!(m(b, o, t), diffy::merge(b, o, t));
        assert_eq!(m(b, o, t).unwrap(), "1x\n2\n3\n4\n5x\n");
    }

    #[test]
    fn one_side_equal_to_the_base_takes_the_other() {
        let (b, t) = ("1\n2\n3\n", "1\nx\n3\n");
        assert_eq!(m(b, b, t).unwrap(), t);
        assert_eq!(m(b, t, b).unwrap(), t);
    }

    #[test]
    fn the_same_edit_on_both_sides_merges_once() {
        let (b, s) = ("1\n2\n3\n", "1\nx\ny\n3\n");
        assert_eq!(m(b, s, s).unwrap(), s);
    }

    /// Both fixed line 2 the same way; ours also fixed line 3. diffy alone
    /// reports the region as a conflict.
    #[test]
    fn a_shared_edit_next_to_a_one_sided_edit_is_clean() {
        let b = "1\n2\n3\n4\n";
        let o = "1\n2x\n3x\n4\n";
        let t = "1\n2x\n3\n4\n";
        assert!(diffy::merge(b, o, t).is_err(), "diffy's region conflict");
        assert_eq!(m(b, o, t).unwrap(), o);
        assert_eq!(m(b, t, o).unwrap(), o);
        // Theirs also changed line 1: apart from ours' line 3.
        let t1 = "1y\n2x\n3\n4\n";
        assert_eq!(m(b, o, t1).unwrap(), "1y\n2x\n3x\n4\n");
    }

    #[test]
    fn real_conflicts_stay_exactly_as_diffy_writes_them() {
        let b = "1\n2\n3\n";
        let (o, t) = ("1\na\n3\n", "1\nb\n3\n");
        assert_eq!(m(b, o, t), diffy::merge(b, o, t));
        // Adjacent different edits still conflict.
        let (o, t) = ("1\n2a\n3\n", "1\n2\n3b\n");
        assert_eq!(m(b, o, t), diffy::merge(b, o, t));
        // Two insertions at one place.
        let (o, t) = ("1\n2\nx\n3\n", "1\n2\ny\n3\n");
        assert_eq!(m(b, o, t), diffy::merge(b, o, t));
    }

    /// One region is a real conflict, another only looked like one: the
    /// marked text keeps the first and merges the second.
    #[test]
    fn only_real_conflicts_keep_markers() {
        let b = "a\nb\nc\nd\ne\nf\ng\n";
        let o = "a\nB\nC\nd\ne\nf1\ng\n";
        let t = "a\nB\nc\nd\ne\nf2\ng\n";
        let got = m(b, o, t).unwrap_err();
        assert_eq!(
            got,
            "a\nB\nC\nd\ne\n<<<<<<< ours\nf1\n||||||| original\nf\n=======\nf2\n>>>>>>> theirs\ng\n"
        );
    }

    #[test]
    fn marker_lookalikes_in_the_texts_are_left_alone() {
        let b = "<<<<<<< ours\n2\n3\n4\n";
        let o = "<<<<<<< ours\n2x\n3x\n4\n";
        let t = "<<<<<<< ours\n2x\n3\n4\n";
        assert_eq!(m(b, o, t).unwrap(), o);
        // A real conflict is written with the requested length.
        let (o, t) = ("<<<<<<< ours\na\n3\n4\n", "<<<<<<< ours\nb\n3\n4\n");
        assert_eq!(m(b, o, t), diffy::merge(b, o, t));
    }

    #[test]
    fn texts_without_a_final_newline_are_not_refined() {
        let b = "1\n2\n3";
        let o = "1\n2x\n3x";
        let t = "1\n2x\n3";
        assert_eq!(m(b, o, t), diffy::merge(b, o, t));
    }
}

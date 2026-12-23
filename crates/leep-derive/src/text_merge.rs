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
//!
//! diffy's line diff takes time quadratic in the differing lines and cannot
//! be interrupted, so every merge is priced first, in steps counted from the
//! texts alone ([`MergeWork`], ADR 0122), and refused if it costs too much.
//! A deadline would make results depend on how busy the server is.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use diffy::{ConflictStyle, MergeOptions};
use leep_core::{Error, Result as CoreResult};
use similar::{capture_diff_slices, Algorithm, DiffOp};
use tokio::sync::Semaphore;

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

/// Most steps one file's merge may cost: at most about 5 seconds of one core,
/// with the pricing. Two sides that each rewrite 11,000 lines into 11,000 others still merge.
pub(crate) const MAX_FILE_STEPS: u64 = 1 << 28;

/// Most steps all the files of one merge, rebase or land (its whole stack)
/// may cost together.
pub(crate) const MAX_OPERATION_STEPS: u64 = 1 << 29;

/// The merge costs more than [`MAX_FILE_STEPS`], or than what its
/// operation has left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TooCostly;

/// What one operation's text merges have cost so far. One per request (and
/// per attempt of a land), so whether a merge is refused depends only on its
/// inputs. Clones share what is left.
#[derive(Clone)]
pub(crate) struct MergeWork {
    left: Arc<AtomicU64>,
    /// Set for a merge made only to compare with: it stores no merged text,
    /// and merges the text of no file this does not name.
    compare: Option<PathFilter>,
}

pub(crate) type PathFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

impl MergeWork {
    pub(crate) fn new() -> Self {
        Self::with_steps(MAX_OPERATION_STEPS)
    }

    pub(crate) fn with_steps(steps: u64) -> Self {
        MergeWork {
            left: Arc::new(AtomicU64::new(steps)),
            compare: None,
        }
    }

    /// For a merge whose outcome matters only at the paths `at` names, and
    /// only to compare with: at others, a file both sides changed is
    /// reported as a conflict, and no merged text is stored.
    pub(crate) fn comparing(at: PathFilter) -> Self {
        MergeWork {
            compare: Some(at),
            ..Self::new()
        }
    }

    /// Whether the texts of `path` are to be merged.
    pub(crate) fn merges_text_of(&self, path: &str) -> bool {
        self.compare.as_ref().is_none_or(|at| at(path))
    }

    /// Whether a merged text is to be stored.
    pub(crate) fn stores(&self) -> bool {
        self.compare.is_none()
    }

    /// Pay for merging `base`, `ours` and `theirs`, before doing it.
    fn charge(&self, base: &str, ours: &str, theirs: &str) -> Result<(), TooCostly> {
        // One operation's merges run one after another.
        let left = self.left.load(Ordering::Relaxed);
        let cost = merge_cost(base, ours, theirs, left.min(MAX_FILE_STEPS)).ok_or(TooCostly)?;
        self.left.store(left - cost, Ordering::Relaxed);
        Ok(())
    }
}

/// Steps it takes to merge the texts, or `None` if more than `limit`.
/// Finding out never takes longer than a merge at the limit.
fn merge_cost(base: &str, ours: &str, theirs: &str, limit: u64) -> Option<u64> {
    // Splitting, hashing and copying the text.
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

/// Numbers lines so that equal lines, and only those, have equal numbers.
#[derive(Default)]
struct LineIds<'a>(HashMap<&'a str, u32>);

impl<'a> LineIds<'a> {
    fn id(&mut self, line: &'a str) -> u32 {
        let next = self.0.len() as u32;
        *self.0.entry(line).or_insert(next)
    }

    fn of(&mut self, text: &'a str) -> Vec<u32> {
        text.split_inclusive('\n').map(|l| self.id(l)).collect()
    }

    fn of_lines(&mut self, lines: &[&'a str]) -> Vec<u32> {
        lines.iter().map(|l| self.id(l)).collect()
    }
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
/// too, so it shows only real conflicts. [`TooCostly`] when `work` cannot
/// pay for the merge; nothing is merged then.
pub(crate) fn merge3(
    base: &str,
    ours: &str,
    theirs: &str,
    marker_len: usize,
    work: &MergeWork,
) -> Result<Result<String, String>, TooCostly> {
    work.charge(base, ours, theirs)?;
    Ok(merge3_unpriced(base, ours, theirs, marker_len))
}

/// Most lines, and bytes, the three texts may have together to be merged on
/// the async worker that asks: a few milliseconds at worst.
const MAX_INLINE_LINES: usize = 2_000;
const MAX_INLINE_BYTES: usize = 64 << 10;

/// [`merge3`] for async callers: all but small merges run on a blocking
/// thread under [`merge_permits`], so they hold no async worker.
pub(crate) async fn merge3_async(
    base: String,
    ours: String,
    theirs: String,
    marker_len: usize,
    work: &MergeWork,
) -> CoreResult<Result<Result<String, String>, TooCostly>> {
    let texts = [&base, &ours, &theirs];
    let small = texts.iter().map(|t| t.len()).sum::<usize>() <= MAX_INLINE_BYTES
        && texts.iter().flat_map(|t| t.lines()).count() <= MAX_INLINE_LINES;
    if small {
        return Ok(merge3(&base, &ours, &theirs, marker_len, work));
    }
    let permit = merge_permits()
        .acquire_owned()
        .await
        .map_err(|e| Error::Other(format!("merge permits: {e}")))?;
    let work = work.clone();
    // The permit moves into the task, so a caller that gives up does not let
    // another merge start beside this one.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        merge3(&base, &ours, &theirs, marker_len, &work)
    })
    .await
    .map_err(|e| Error::Other(format!("text merge: {e}")))
}

/// `ours` and `theirs` with every region where they differ between
/// conflict markers `marker_len` long (`<<<<<<< ours`, `=======`,
/// `>>>>>>> theirs`), and nothing taken from either side: for a path where
/// a land cannot tell the stack's own change from one it leaves out
/// (ADR 0135), so a person decides. Lines equal on both sides stay as they
/// are. [`TooCostly`] when `work` cannot pay for the diff.
pub(crate) fn mark_differences(
    ours: &str,
    theirs: &str,
    marker_len: usize,
    work: &MergeWork,
) -> Result<String, TooCostly> {
    // The diff of `ours` against itself costs nothing: this prices the one
    // diff of `ours` against `theirs`.
    work.charge(ours, ours, theirs)?;
    let (o, t): (Vec<&str>, Vec<&str>) = (
        ours.split_inclusive('\n').collect(),
        theirs.split_inclusive('\n').collect(),
    );
    let mut out = String::with_capacity(ours.len() + theirs.len());
    let push = |out: &mut String, lines: &[&str]| {
        for l in lines {
            out.push_str(l);
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
    };
    // Unequal ops next to each other make one region.
    let mut region: Option<(std::ops::Range<usize>, std::ops::Range<usize>)> = None;
    let flush =
        |out: &mut String,
         region: &mut Option<(std::ops::Range<usize>, std::ops::Range<usize>)>| {
            if let Some((a, b)) = region.take() {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&"<".repeat(marker_len));
                out.push_str(" ours\n");
                push(out, &o[a]);
                out.push_str(&"=".repeat(marker_len));
                out.push('\n');
                push(out, &t[b]);
                out.push_str(&">".repeat(marker_len));
                out.push_str(" theirs\n");
            }
        };
    for op in capture_diff_slices(Algorithm::Myers, &o, &t) {
        match op {
            DiffOp::Equal { old_index, len, .. } => {
                flush(&mut out, &mut region);
                for l in &o[old_index..old_index + len] {
                    out.push_str(l);
                }
            }
            other => {
                let (a, b) = (other.old_range(), other.new_range());
                region = Some(match region.take() {
                    Some((ra, rb)) => (ra.start..a.end, rb.start..b.end),
                    None => (a, b),
                });
            }
        }
    }
    flush(&mut out, &mut region);
    Ok(out)
}

/// [`mark_differences`] for async callers, off the async workers for all
/// but small texts, as [`merge3_async`].
pub(crate) async fn mark_differences_async(
    ours: String,
    theirs: String,
    marker_len: usize,
    work: &MergeWork,
) -> CoreResult<Result<String, TooCostly>> {
    let small = ours.len() + theirs.len() <= MAX_INLINE_BYTES
        && ours.lines().count() + theirs.lines().count() <= MAX_INLINE_LINES;
    if small {
        return Ok(mark_differences(&ours, &theirs, marker_len, work));
    }
    let permit = merge_permits()
        .acquire_owned()
        .await
        .map_err(|e| Error::Other(format!("merge permits: {e}")))?;
    let work = work.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        mark_differences(&ours, &theirs, marker_len, &work)
    })
    .await
    .map_err(|e| Error::Other(format!("text merge: {e}")))
}

/// Merges running at once, on blocking threads shared with other work
/// (the filesystem blob store): half the cores, at least one.
pub(crate) fn merge_permits() -> Arc<Semaphore> {
    static PERMITS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PERMITS
        .get_or_init(|| {
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
            Arc::new(Semaphore::new((cores / 2).max(1)))
        })
        .clone()
}

fn merge3_unpriced(
    base: &str,
    ours: &str,
    theirs: &str,
    marker_len: usize,
) -> Result<String, String> {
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

    #[test]
    fn mark_differences_marks_every_difference_and_takes_nothing() {
        let work = MergeWork::new();
        let m = |o: &str, t: &str| mark_differences(o, t, 7, &work).unwrap();
        assert_eq!(m("a\nb\n", "a\nb\n"), "a\nb\n");
        assert_eq!(
            m("1\n2\n3\n", "A\n2\n3\n"),
            "<<<<<<< ours\n1\n=======\nA\n>>>>>>> theirs\n2\n3\n"
        );
        // An insertion on one side only is marked too, with an empty side.
        assert_eq!(
            m("1\n3\n", "1\n2\n3\n"),
            "1\n<<<<<<< ours\n=======\n2\n>>>>>>> theirs\n3\n"
        );
        // A last line without a newline never shares a line with a marker.
        assert_eq!(
            m("1\nx", "1\ny"),
            "1\n<<<<<<< ours\nx\n=======\ny\n>>>>>>> theirs\n"
        );
    }

    use super::*;

    fn m(base: &str, ours: &str, theirs: &str) -> Result<String, String> {
        merge3(base, ours, theirs, DEFAULT_MARKER_LEN, &MergeWork::new()).unwrap()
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

    fn numbered(n: usize, f: impl Fn(usize) -> String) -> String {
        (0..n).map(|i| f(i) + "\n").collect()
    }

    fn xorshift(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    /// S-10: two unrelated 40,000-line versions took 16 to 25 s.
    #[test]
    fn two_unrelated_huge_versions_are_refused() {
        let b = numbered(40_000, |i| format!("b{i}"));
        let o = numbered(40_000, |i| format!("o{i}"));
        let t = numbered(40_000, |i| format!("t{i}"));
        let work = MergeWork::new();
        assert_eq!(
            merge3(&b, &o, &t, DEFAULT_MARKER_LEN, &work),
            Err(TooCostly)
        );
        // A small merge of the same operation still goes ahead.
        let small = merge3("1\n2\n3\n", "0\n2\n3\n", "1\n2\n4\n", 7, &work);
        assert_eq!(small, Ok(Ok("0\n2\n4\n".into())));
    }

    /// The same lines in another order: only the search itself can tell how
    /// far apart the texts are.
    #[test]
    fn reordered_lines_are_refused_by_the_search() {
        let n = 3_000;
        let b = numbered(n, |i| i.to_string());
        let o = numbered(n, |i| (i * 7 % n).to_string());
        let cost = merge_cost(&b, &o, &b, u64::MAX >> 1).unwrap();
        assert!(cost > 100_000, "{cost}");
        assert_eq!(merge_cost(&b, &o, &b, cost / 2), None);
        let work = MergeWork::with_steps(cost / 2);
        assert_eq!(
            merge3(&b, &o, &b, DEFAULT_MARKER_LEN, &work),
            Err(TooCostly)
        );
    }

    /// The limit is exact, so the answer never depends on how the search
    /// was cut short.
    #[test]
    fn a_merge_is_refused_only_above_its_cost() {
        let mut s = 0x9e37_79b9_7f4a_7c15;
        for round in 0..300 {
            let mut text = |max: u64| {
                let (n, letters) = (xorshift(&mut s) % max, 1 + xorshift(&mut s) % 9);
                (0..n)
                    .map(|_| format!("{}\n", xorshift(&mut s) % letters))
                    .collect::<String>()
            };
            let (b, o, t) = (text(60), text(60), text(60));
            let cost = merge_cost(&b, &o, &t, MAX_FILE_STEPS).unwrap();
            assert_eq!(merge_cost(&b, &o, &t, cost), Some(cost), "round {round}");
            if cost > 0 {
                assert_eq!(merge_cost(&b, &o, &t, cost - 1), None, "round {round}");
            }
        }
    }

    #[test]
    fn an_operation_pays_for_all_its_files() {
        let (b, o, t) = ("1\n2\n3\n4\n", "0\n2\n3\n4\n", "1\n2\n3\n5\n");
        let cost = merge_cost(b, o, t, MAX_FILE_STEPS).unwrap();
        let work = MergeWork::with_steps(2 * cost);
        for _ in 0..2 {
            assert!(merge3(b, o, t, 7, &work).is_ok());
        }
        assert_eq!(merge3(b, o, t, 7, &work), Err(TooCostly));
    }

    /// What people merge stays far below the limit.
    #[test]
    fn large_ordinary_merges_are_not_refused() {
        // 100,000 lines, 1,000 edits a side.
        let edit = |side: &str, at: usize| {
            numbered(100_000, |i| {
                if i % 100 == at {
                    format!("{side}{i}")
                } else {
                    format!("line {i}")
                }
            })
        };
        let cost = merge_cost(
            &edit("b", 100),
            &edit("o", 0),
            &edit("t", 50),
            MAX_FILE_STEPS,
        );
        assert!(cost.unwrap() < MAX_FILE_STEPS / 8, "{cost:?}");
        // A generated file both sides rebuilt: 10,000 lines, none kept.
        let (b, o, t) = (
            numbered(10_000, |i| format!("b{i}")),
            numbered(10_000, |i| format!("o{i}")),
            numbered(10_000, |i| format!("t{i}")),
        );
        assert!(merge_cost(&b, &o, &t, MAX_FILE_STEPS).is_some());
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

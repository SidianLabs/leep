//! The line-based three-way text merge every merge path shares: `merge`,
//! `rebase`, `land` (all through [`crate::Repo`]'s tree merge) and the
//! review carry check (ADR 0089), so a carried verdict and the server's own
//! rebase always agree byte for byte.
//!
//! The merge itself is [`leep_core::text_merge::merge`]: diffy's diff3
//! merge with one refinement, kept in leep-core so the CLI, which predicts
//! merges before it asks for one (`leep-cli`'s `stacked`), runs the same
//! function. This module prices and schedules it.
//!
//! diffy's line diff takes time quadratic in the differing lines and cannot
//! be interrupted, so every merge is priced first, in steps counted from the
//! texts alone ([`MergeWork`], ADR 0122), and refused if it costs too much.
//! A deadline would make results depend on how busy the server is.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use leep_core::{Error, Result as CoreResult};
use tokio::sync::Semaphore;

pub(crate) use leep_core::text_merge::{longest_marker_run, LineIds, DEFAULT_MARKER_LEN};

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
    Ok(leep_core::text_merge::merge(base, ours, theirs, marker_len))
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

#[cfg(test)]
mod tests {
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
}

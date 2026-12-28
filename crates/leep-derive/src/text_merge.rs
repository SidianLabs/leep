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
use similar::{capture_diff_slices, Algorithm, DiffOp};
use tokio::sync::Semaphore;

pub(crate) use leep_core::text_merge::{
    longest_marker_run, merge_cost, DEFAULT_MARKER_LEN, MAX_FILE_STEPS,
};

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
    /// Bytes merged on the async worker since its last yield.
    unyielded: Arc<AtomicU64>,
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
            unyielded: Arc::default(),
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

    /// Count `bytes` merged on the async worker; true once they pass
    /// [`YIELD_BYTES`] since the last yield, when the caller should yield.
    fn paced(&self, bytes: usize) -> bool {
        let total = self.unyielded.fetch_add(bytes as u64, Ordering::Relaxed) + bytes as u64;
        if total < YIELD_BYTES {
            return false;
        }
        self.unyielded.store(0, Ordering::Relaxed);
        true
    }
}

/// Bytes of small merges run back to back on the async worker between
/// yields: a millisecond or two of merging. A land of 1,000 files of a few
/// KiB yields a few dozen times, not once per file.
const YIELD_BYTES: u64 = 256 << 10;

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
/// the async worker that asks: about ten milliseconds when they share few
/// lines, far less for most.
const MAX_INLINE_LINES: usize = 2_000;
const MAX_INLINE_BYTES: usize = 64 << 10;

/// Larger texts of lines of ordinary length are still merged there when
/// their merge is cheap, up to these sizes and this price: a land's merges
/// run ahead of every land queued behind it, where the way to a blocking
/// thread and back costs more than such a merge. The price does not see all
/// of it (lines added in one place cost nothing to find, but are copied and
/// looked at again in a conflict), so the lines are what bounds the wait:
/// up to about six milliseconds, with the pricing.
const MAX_CHEAP_LINES: usize = 10_000;
const MAX_CHEAP_BYTES: usize = 128 << 10;
const MAX_CHEAP_LINE: usize = 1_000;
const MAX_CHEAP_STEPS: u64 = 1 << 16;

/// Whether [`merge3_async`] merges the texts on the worker that asks.
fn merges_inline(base: &str, ours: &str, theirs: &str) -> bool {
    let texts = [base, ours, theirs];
    let bytes = texts.iter().map(|t| t.len()).sum::<usize>();
    if bytes > MAX_CHEAP_BYTES {
        return false;
    }
    let (mut lines, mut longest) = (0, 0);
    for line in texts.iter().flat_map(|t| t.lines()) {
        lines += 1;
        longest = longest.max(line.len());
    }
    (bytes <= MAX_INLINE_BYTES && lines <= MAX_INLINE_LINES)
        || (lines <= MAX_CHEAP_LINES
            && longest <= MAX_CHEAP_LINE
            && merge_cost(base, ours, theirs, MAX_CHEAP_STEPS).is_some())
}

/// [`merge3`] for async callers: all but small and cheap merges run on a
/// blocking thread under [`merge_permits`], so they hold no async worker;
/// a small or cheap one runs here and then yields.
pub(crate) async fn merge3_async(
    base: String,
    ours: String,
    theirs: String,
    marker_len: usize,
    work: &MergeWork,
) -> CoreResult<Result<Result<String, String>, TooCostly>> {
    if merges_inline(&base, &ours, &theirs) {
        let merged = merge3(&base, &ours, &theirs, marker_len, work);
        // A land or merge may run thousands of these back to back: they
        // give the worker back by the bytes merged, so they share it.
        if work.paced(base.len() + ours.len() + theirs.len()) {
            tokio::task::yield_now().await;
        }
        return Ok(merged);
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
        let marked = mark_differences(&ours, &theirs, marker_len, work);
        if work.paced(ours.len() + theirs.len()) {
            tokio::task::yield_now().await;
        }
        return Ok(marked);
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
/// (the filesystem blob store): half the cores, at least one. A set of
/// their own, not [`leep_core::cpu_step::permits`]: a land's merges run
/// while its batch holds the ref, and must not queue behind other
/// requests' steps.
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

    /// Lines that end in CRLF are lines like others: their ends come back as
    /// they were, and a side that changed only the ends changed the lines.
    #[test]
    fn lines_that_end_in_crlf_merge_with_their_ends() {
        let crlf = |t: &str| t.replace('\n', "\r\n");
        let (b, o, t) = (
            crlf("1\n2\n3\n4\n5\n"),
            crlf("1x\n2\n3\n4\n5\n"),
            crlf("1\n2\n3\n4\n5x\n"),
        );
        assert_eq!(m(&b, &o, &t).unwrap(), crlf("1x\n2\n3\n4\n5x\n"));
        let t = crlf("1y\n2\n3\n4\n5\n");
        assert_eq!(
            m(&b, &o, &t).unwrap_err(),
            "<<<<<<< ours\n1x\r\n||||||| original\n1\r\n=======\n1y\r\n>>>>>>> theirs\n\
             2\r\n3\r\n4\r\n5\r\n"
        );
        // Ours has LF ends now, theirs changed line 5.
        let (lf, t) = ("1\n2\n3\n4\n5\n", crlf("1\n2\n3\n4\n5x\n"));
        assert_eq!(m(&b, lf, &b).unwrap(), lf);
        assert!(m(&b, lf, &t).is_err());
    }

    /// An empty text on any side, or on all.
    #[test]
    fn an_empty_text_merges_as_one_without_lines() {
        let (x, y) = ("1\n2\n", "1\n3\n");
        assert_eq!(m("", "", "").unwrap(), "");
        assert_eq!(m("", x, "").unwrap(), x);
        assert_eq!(m("", "", x).unwrap(), x);
        assert_eq!(m("", x, x).unwrap(), x);
        assert_eq!(m(x, "", x).unwrap(), "");
        assert_eq!(m(x, x, "").unwrap(), "");
        assert_eq!(m(x, "", "").unwrap(), "");
        let conflict = |o: &str, b: &str, t: &str| {
            format!("<<<<<<< ours\n{o}||||||| original\n{b}=======\n{t}>>>>>>> theirs\n")
        };
        assert_eq!(m("", x, y).unwrap_err(), conflict(x, "", y));
        assert_eq!(m(x, "", y).unwrap_err(), conflict("", x, y));
        assert_eq!(m(x, y, "").unwrap_err(), conflict(y, x, ""));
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

    /// A small change to a long file is not sent to a blocking thread; what
    /// could hold the worker is.
    #[test]
    fn only_small_or_cheap_merges_run_on_the_async_worker() {
        let first = |n: usize, l: &str| {
            let l = l.to_string();
            numbered(n, move |i| {
                if i == 0 {
                    l.clone()
                } else {
                    format!("line {i}")
                }
            })
        };
        // One line of 2,570: more lines than a small merge has.
        assert!(merges_inline(
            &first(2_570, "a"),
            &first(2_570, "b"),
            &first(2_570, "c")
        ));
        // A side rewritten: small enough to be merged here, or not.
        let all = |n: usize, c: char| numbered(n, move |i| format!("{c}{i}"));
        assert!(merges_inline(
            &all(500, 'a'),
            &all(500, 'b'),
            &all(500, 'c')
        ));
        assert!(!merges_inline(
            &all(2_000, 'a'),
            &all(2_000, 'b'),
            &all(2_000, 'c')
        ));
        // Lines added in one place cost nothing by the price, but make one
        // large conflict: merged here only up to the line limit.
        let half = MAX_CHEAP_LINES / 2;
        assert!(merges_inline("", &all(half, 'a'), &all(half, 'b')));
        assert!(!merges_inline("", &all(half, 'a'), &all(half + 1, 'b')));
        // Cheap by its price, but too many bytes, or a very long line.
        let wide = numbered(2_100, |i| format!("{i:070}"));
        assert!(wide.len() > MAX_CHEAP_BYTES);
        assert!(!merges_inline(&wide, "", ""));
        let long = |n: usize| "\n".repeat(2_100) + &"x".repeat(n);
        assert!(merges_inline(&long(MAX_CHEAP_LINE), "", ""));
        assert!(!merges_inline(&long(MAX_CHEAP_LINE + 1), "", ""));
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

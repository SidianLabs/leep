//! A branch stacked on a branch that has since landed as one squash.
//!
//! On a server that does not count what a squash holds, a merge of the
//! target into such a branch, or a squash of it, takes the target from
//! before the squash as the base. A commit of the branch that undoes part
//! of the squashed branch then loses to the squash without a conflict.
//!
//! Without any row, the client can still see one sign: a changeset M on the
//! target since the plain base P whose root tree equals that of a commit C
//! in the branch's own history since P. The target then holds the branch
//! up to C, and C is a true base. Each path P to C changed is merged here
//! twice, against P and against C; where the merge against P is clean and
//! gives another file than the one against C, a merge against P would lose
//! something in silence, and the command stops before it changes anything.
//!
//! What the client cannot see: a squashed branch that got more commits
//! after this branch started on it leaves no equal tree, and a merge can
//! then lose a change in silence too. Copying the branch's own commits onto
//! a new ref is the safe way whenever the lower ref has been squashed.

use std::collections::{HashMap, HashSet};

use leep_core::api::{DiffEntry, FileInfo, LogSummaryEntry};
use leep_core::{ChangesetId, FileKind, Hash};

use crate::client::{Client, LogQuery};
use crate::commands::Ctx;
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{one_line, plural, short};

/// What the branch side walk reads: its commits since the plain base are
/// usually a handful, and a longer branch is only warned about.
const BRANCH_PAGE: u32 = 256;
/// The first page of the target's walk; the second asks for the rest.
const TARGET_FIRST_PAGE: u32 = 64;
/// The most the target's walk reads in one request.
const TARGET_MAX: u64 = 10_000;
/// Paths named when the command stops.
const NAMED_PATHS: usize = 5;
/// The most file bytes read to merge paths here; a path whose texts would
/// pass it is not compared.
const COMPARED_BYTES: u64 = 32 << 20;
/// What all the check's text merges may cost together, in the steps of the
/// server's price. The price covers the two diffs of a merge, not the
/// refinement of its conflict regions, so the time is a measured figure, not
/// a bound: in a release build the dearest merge measured that it lets
/// through (two sides that each rewrite all 8,000 lines of a file) took about
/// 1.4 s, and a merge past it was refused by its price in 0.5 s or less, so
/// the check takes about two seconds at worst; a 10 MB file was priced,
/// merged or refused in about 0.2 s (`price_bounds_the_check`).
const CHECK_STEPS: u64 = 1 << 27;
/// Names tried for the new ref: `BRANCH-2` up to this.
const FREE_NAME_TRIES: u32 = 9;

/// Where a branch stands against a target that may hold part of it.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing found that a merge against the plain base could lose.
    Clear,
    /// The target holds the branch up to `held`, not its tip, as `squash`,
    /// and a merge against the plain base would lose nothing: no refusal,
    /// but what a later refusal can name as its evidence.
    Held {
        squash: ChangesetId,
        held: ChangesetId,
    },
    /// The check could not run to the end: say this line and go on.
    Unchecked(String),
    /// The target holds the branch up to `held` as `squash`. A merge
    /// against the plain base would lose what the branch did since in
    /// `lost`; `uncompared` were too large to merge here. `own` are the
    /// branch's commits that are not in `held`'s history nor on the target,
    /// oldest first; `merges` are those of them with more than one parent.
    Risk {
        squash: ChangesetId,
        held: ChangesetId,
        /// `held` is the branch's tip: the target holds all of it.
        whole: bool,
        lost: Vec<String>,
        uncompared: Vec<String>,
        own: Vec<ChangesetId>,
        merges: Vec<ChangesetId>,
    },
    /// Equal trees on both sides with no pair newest on both: which commit
    /// the target holds cannot be told.
    Ambiguous,
}

/// The pair of equal trees, if any (see [`Outcome`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Pair {
    None,
    One {
        squash: ChangesetId,
        held: ChangesetId,
    },
    Ambiguous,
}

/// Find the pair newest on both sides. `target` and `branch` are each
/// side's changesets above the plain base, newest first; changesets on both
/// sides and trees equal to the base's (`base_tree`) do not count, so a
/// target that landed the branch and then reverted it is not taken for one
/// that holds it.
pub fn find_pair(base_tree: Hash, target: &[LogSummaryEntry], branch: &[LogSummaryEntry]) -> Pair {
    let on_target: HashSet<ChangesetId> = target.iter().map(|e| e.id).collect();
    let mut newest_with: HashMap<Hash, (usize, ChangesetId)> = HashMap::new();
    for (i, e) in branch.iter().enumerate() {
        if e.root_tree != base_tree && !on_target.contains(&e.id) {
            newest_with.entry(e.root_tree).or_insert((i, e.id));
        }
    }
    let on_branch: HashSet<ChangesetId> = branch.iter().map(|e| e.id).collect();
    let matches: Vec<(ChangesetId, usize, ChangesetId)> = target
        .iter()
        .filter(|e| !on_branch.contains(&e.id))
        .filter_map(|e| newest_with.get(&e.root_tree).map(|(i, c)| (e.id, *i, *c)))
        .collect();
    let Some(&(squash, first_c, held)) = matches.first() else {
        return Pair::None;
    };
    // The newest match on the target must also be the newest on the branch.
    if matches.iter().any(|(_, i, _)| *i < first_c) {
        return Pair::Ambiguous;
    }
    Pair::One { squash, held }
}

/// [`find_pair`] over the branch's commits outside `counted`'s history,
/// when a server that counts squashes merges against `counted`: one inside
/// it is merged right, and must neither hide a pair above it nor make one
/// ambiguous. Each side's commits that are on the other stay out, as
/// find_pair leaves them out. `leep merge` and `leep restack` both pair so.
pub fn find_pair_above(
    base_tree: Hash,
    target: &[LogSummaryEntry],
    branch: &[LogSummaryEntry],
    counted: Option<ChangesetId>,
) -> Pair {
    let Some(c) = counted else {
        return find_pair(base_tree, target, branch);
    };
    let counted_held = history(branch, c);
    let on_target: HashSet<ChangesetId> = target.iter().map(|e| e.id).collect();
    let on_branch: HashSet<ChangesetId> = branch.iter().map(|e| e.id).collect();
    let mine: Vec<LogSummaryEntry> = branch
        .iter()
        .filter(|e| !counted_held.contains(&e.id) && !on_target.contains(&e.id))
        .cloned()
        .collect();
    let theirs: Vec<LogSummaryEntry> = target
        .iter()
        .filter(|e| !on_branch.contains(&e.id))
        .cloned()
        .collect();
    find_pair(base_tree, &theirs, &mine)
}

/// One path's state: absent, or a file's kind and content.
pub type State = Option<(FileKind, Hash)>;

/// A three-way merge of one path as the server's merge does it
/// (`resolve3` in leep-derive): kind and content resolve apart, and two
/// different edits of a text merge by line, with the server's own line
/// merge ([`leep_core::text_merge::merge`]). `Err` is a conflict. `text`
/// gives a blob's bytes, or `None` if it was not read.
///
/// Where this and the server can still differ: the server refuses a text
/// merge that would cost too much (ADR 0122) and conflicts on a result
/// that is an object's preimage. Both make the server's merge fail or
/// conflict, which is loud, so a clean merge here that the server refuses
/// can only make the check stop where it need not.
pub fn merge3(
    base: State,
    ours: State,
    theirs: State,
    texts: &Texts,
) -> std::result::Result<State, Conflict> {
    if ours == theirs || theirs == base {
        return Ok(ours);
    }
    if ours == base {
        return Ok(theirs);
    }
    let (Some((ok, oc)), Some((tk, tc))) = (ours, theirs) else {
        return Err(Conflict::Seen);
    };
    let (bk, bc) = (base.map(|b| b.0), base.map(|b| b.1));
    let kind = if ok == tk {
        ok
    } else if bk == Some(ok) {
        tk
    } else if bk == Some(tk) {
        ok
    } else {
        return Err(Conflict::Seen);
    };
    let content = if oc == tc || bc == Some(tc) {
        oc
    } else if bc == Some(oc) {
        tc
    } else {
        if ok == FileKind::Symlink || tk == FileKind::Symlink {
            return Err(Conflict::Seen);
        }
        let read = |h: Option<Hash>| match h {
            None => Some(Vec::new()),
            Some(h) => (texts.read)(&h),
        };
        let (Some(b), Some(o), Some(t)) = (read(bc), read(Some(oc)), read(Some(tc))) else {
            return Err(Conflict::NotCompared);
        };
        let (Ok(b), Ok(o), Ok(t)) = (
            std::str::from_utf8(&b),
            std::str::from_utf8(&o),
            std::str::from_utf8(&t),
        ) else {
            return Err(Conflict::Seen);
        };
        texts.merge(b, o, t)?
    };
    Ok(Some((kind, content)))
}

/// Why [`merge3`] gave no file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    /// The merge conflicts.
    Seen,
    /// A text it needed was not read, or merging it was past the check's
    /// price.
    NotCompared,
}

/// The texts the check merges, and what merging them may still cost: the
/// server's price ([`leep_core::text_merge::merge_cost`], ADR 0122), for
/// all of one check together, so two large files with most lines changed
/// cannot hold the command for long. Once a merge is past what is left, no
/// further text is merged, so pricing costs at most as much again.
pub struct Texts<'a> {
    read: &'a dyn Fn(&Hash) -> Option<Vec<u8>>,
    left: std::cell::Cell<u64>,
    spent: std::cell::Cell<bool>,
}

impl<'a> Texts<'a> {
    pub fn new(read: &'a dyn Fn(&Hash) -> Option<Vec<u8>>, steps: u64) -> Self {
        Texts {
            read,
            left: std::cell::Cell::new(steps),
            spent: std::cell::Cell::new(false),
        }
    }

    fn merge(&self, b: &str, o: &str, t: &str) -> std::result::Result<Hash, Conflict> {
        use leep_core::text_merge::{merge, merge_cost, DEFAULT_MARKER_LEN, MAX_FILE_STEPS};
        if self.spent.get() {
            return Err(Conflict::NotCompared);
        }
        let left = self.left.get();
        let Some(cost) = merge_cost(b, o, t, left.min(MAX_FILE_STEPS)) else {
            self.spent.set(true);
            return Err(Conflict::NotCompared);
        };
        self.left.set(left - cost);
        match merge(b, o, t, DEFAULT_MARKER_LEN) {
            Ok(merged) => Ok(Hash::of_blob(merged.as_bytes())),
            Err(_) => Err(Conflict::Seen),
        }
    }
}

/// What a merge against the plain base does to one path, against what a
/// merge against C does (see the module doc).
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The merge against P conflicts, or gives what the one against C gives.
    Safe,
    /// The merge against P is clean and gives another file, or the one
    /// against C conflicts.
    Lost,
    /// A text was not read.
    NotCompared,
}

/// The [`Verdict`] for one path from its states at P, C, the branch's tip
/// and the target's head.
pub fn verdict(p: State, c: State, tip: State, head: State, texts: &Texts) -> Verdict {
    match (merge3(p, tip, head, texts), merge3(c, tip, head, texts)) {
        (Err(Conflict::NotCompared), _) | (Ok(_), Err(Conflict::NotCompared)) => {
            Verdict::NotCompared
        }
        (Err(Conflict::Seen), _) => Verdict::Safe,
        (Ok(_), Err(Conflict::Seen)) => Verdict::Lost,
        (Ok(a), Ok(b)) if a == b => Verdict::Safe,
        (Ok(_), Ok(_)) => Verdict::Lost,
    }
}

/// Texts a [`merge3`] of these states may read: every content when at
/// least two sides changed it differently.
fn texts_needed(base: State, ours: State, theirs: State, out: &mut Vec<Hash>) {
    if ours == theirs || ours == base || theirs == base {
        return;
    }
    let (Some((_, oc)), Some((_, tc))) = (ours, theirs) else {
        return;
    };
    let bc = base.map(|b| b.1);
    if oc == tc || bc == Some(oc) || bc == Some(tc) {
        return;
    }
    out.extend(bc);
    out.extend([oc, tc]);
}

fn state(f: &Option<FileInfo>) -> State {
    f.as_ref().map(|f| (f.kind, f.content))
}

/// One side's changesets above generation `floor`, newest first, in at
/// most two requests: `None` when the walk did not get there.
pub(crate) fn above(
    client: &Client,
    from: &ChangesetId,
    floor: u64,
    first: u32,
    most: u64,
) -> Result<Option<Vec<LogSummaryEntry>>> {
    let mut out = Vec::new();
    let mut q = LogQuery {
        limit: Some(first),
        ..Default::default()
    };
    for page in 0..2 {
        let resp = client.log_summary(from, &q)?;
        for e in resp.entries {
            if e.generation <= floor {
                return Ok(Some(out));
            }
            out.push(e);
        }
        let Some(next) = resp.next else {
            return Ok(Some(out));
        };
        if page == 1 {
            break;
        }
        let newest = out.first().map_or(floor, |e| e.generation);
        // One entry more than `most`, to see the floor below that many.
        let left = (newest.saturating_sub(floor) + 64).min(most) + 1;
        let Ok(left) = u32::try_from(left.saturating_sub(out.len() as u64).max(1)) else {
            break;
        };
        q = LogQuery {
            limit: Some(left),
            after: Some(next),
            ..Default::default()
        };
    }
    Ok(None)
}

/// Check `tip`'s branch against `head`'s target, whose plain merge base is
/// `base`. Reads two logs (three past 64 changesets on the target); only
/// when the target holds an equal tree does it read three diffs and the
/// texts it merges.
///
/// `counted` is the base a server that counts squashes merges against, when
/// it is not `base`. Its rows know only the squashes of the branch's own
/// commits: a lower ref that was restacked and squashed again holds copies
/// they do not know. So the look still runs, from the plain base, over the
/// branch's commits outside `counted`'s history (what the server merges
/// right), and a pair found there is merged here against `counted`.
///
/// `squashing` is for `leep land --squash`: a branch the target holds whole
/// is then clear, since landing it again is what was asked for. (A server
/// that counts squashes refuses that squash before it gets here.)
pub fn check(
    ctx: &Ctx,
    tip: ChangesetId,
    head: ChangesetId,
    base: ChangesetId,
    counted: Option<ChangesetId>,
    squashing: bool,
) -> Outcome {
    match check_inner(ctx, tip, head, base, counted, squashing) {
        Ok(o) => o,
        Err(e) => Outcome::Unchecked(format!(
            "could not check for a squash of this branch on the target ({}); going on",
            one_line(e.message())
        )),
    }
}

fn check_inner(
    ctx: &Ctx,
    tip: ChangesetId,
    head: ChangesetId,
    base: ChangesetId,
    counted: Option<ChangesetId>,
    squashing: bool,
) -> Result<Outcome> {
    let client = &ctx.client;
    let unchecked = || {
        Outcome::Unchecked(
            "could not check for a squash of this branch on the target (too much history \
             since their merge base); going on"
                .into(),
        )
    };
    // The base is in the branch's own log, with its generation and tree,
    // so it costs no request of its own.
    let q = LogQuery {
        limit: Some(BRANCH_PAGE),
        ..Default::default()
    };
    let mut branch = client.log_summary(&tip, &q)?.entries;
    let Some(at) = branch.iter().position(|e| e.id == base) else {
        return Ok(unchecked());
    };
    let (floor, base_tree) = (branch[at].generation, branch[at].root_tree);
    branch.retain(|e| e.generation > floor);
    let Some(target) = above(client, &head, floor, TARGET_FIRST_PAGE, TARGET_MAX)? else {
        return Ok(unchecked());
    };
    let (squash, held) = match find_pair_above(base_tree, &target, &branch, counted) {
        Pair::None => return Ok(Outcome::Clear),
        Pair::Ambiguous => return Ok(Outcome::Ambiguous),
        Pair::One { squash, held } => (squash, held),
    };
    // The target holds the whole branch. A squash of it again is asked to
    // land the branch's files again, the target's reverts of them
    // included. A merge has nothing to bring in, and against the old base
    // it would bring back what the target reverted: the rule runs.
    if held == tip && squashing {
        return Ok(Outcome::Clear);
    }
    let from = counted.unwrap_or(base);
    // Only a path P to C changed can merge differently against the two.
    let before = client.diff(Some(&from), &held, None)?.entries;
    let since = client.diff(Some(&held), &tip, None)?.entries;
    let on_target = client.diff(Some(&from), &head, None)?.entries;
    let mut sizes: HashMap<Hash, u64> = HashMap::new();
    for e in before.iter().chain(&since).chain(&on_target) {
        for f in [&e.old, &e.new].into_iter().flatten() {
            sizes.insert(f.content, f.size);
        }
    }
    let by_path = |entries: &[DiffEntry]| -> HashMap<String, State> {
        entries
            .iter()
            .map(|e| (e.path.to_string(), state(&e.new)))
            .collect()
    };
    let (since, on_target) = (by_path(&since), by_path(&on_target));
    let rows: Vec<(String, [State; 4])> = before
        .iter()
        .map(|e| {
            let (p, c) = (state(&e.old), state(&e.new));
            let path = e.path.to_string();
            let t = since.get(&path).copied().unwrap_or(c);
            let h = on_target.get(&path).copied().unwrap_or(p);
            (path, [p, c, t, h])
        })
        .collect();
    // Read the texts the merges need, smallest paths first, up to the limit.
    let size = |h: &Hash| sizes.get(h).copied().unwrap_or(u64::MAX);
    let mut wanted: Vec<(Vec<Hash>, u64)> = rows
        .iter()
        .map(|(_, [p, c, t, h])| {
            let mut need = Vec::new();
            texts_needed(*p, *t, *h, &mut need);
            texts_needed(*c, *t, *h, &mut need);
            need.sort();
            need.dedup();
            let bytes = need.iter().map(size).fold(0u64, u64::saturating_add);
            (need, bytes)
        })
        .collect();
    wanted.sort_by_key(|w| w.1);
    let mut read: HashSet<Hash> = HashSet::new();
    let mut total = 0u64;
    for (need, _) in &wanted {
        let new: u64 = need
            .iter()
            .filter(|h| !read.contains(h))
            .map(size)
            .fold(0, u64::saturating_add);
        if new > 0 && total.saturating_add(new) > COMPARED_BYTES {
            continue;
        }
        total += new;
        read.extend(need.iter().copied());
    }
    crate::materialize::download(
        ctx,
        read.iter()
            .map(|h| (*h, sizes.get(h).copied().unwrap_or(0))),
    )?;
    let text = |h: &Hash| {
        if read.contains(h) {
            ctx.cache.get(h)
        } else {
            None
        }
    };
    let texts = Texts::new(&text, CHECK_STEPS);
    let (mut lost, mut uncompared) = (Vec::new(), Vec::new());
    for (path, [p, c, t, h]) in &rows {
        match verdict(*p, *c, *t, *h, &texts) {
            Verdict::Safe => {}
            Verdict::Lost => lost.push(path.clone()),
            Verdict::NotCompared => uncompared.push(path.clone()),
        }
    }
    if lost.is_empty() && uncompared.is_empty() {
        return Ok(if held == tip {
            Outcome::Clear
        } else {
            Outcome::Held { squash, held }
        });
    }
    let (own, merges) = own_commits(&branch, &target, held, counted);
    Ok(Outcome::Risk {
        squash,
        held,
        whole: held == tip,
        lost,
        uncompared,
        own,
        merges,
    })
}

/// `from` and its history within `branch` (the branch's log above the
/// plain base; a path down from `from` to anything above the base stays
/// above it, since generations fall along every parent).
fn history(branch: &[LogSummaryEntry], from: ChangesetId) -> HashSet<ChangesetId> {
    let by_id: HashMap<ChangesetId, &LogSummaryEntry> = branch.iter().map(|e| (e.id, e)).collect();
    let mut out: HashSet<ChangesetId> = HashSet::from([from]);
    let mut todo = vec![from];
    while let Some(c) = todo.pop() {
        for p in by_id.get(&c).map_or(&[][..], |e| &e.parents[..]) {
            if by_id.contains_key(p) && out.insert(*p) {
                todo.push(*p);
            }
        }
    }
    out
}

/// The branch's commits that are neither in `held`'s history nor in
/// `counted`'s (the base a server that counts squashes merges against) nor
/// on the target, oldest first, and those of them that are merges.
/// `branch` is the branch's log above the plain base, newest first. A
/// counted base off `held`'s line (the branch merged a ref the target
/// squashed) is held too: its commits are not the branch's to copy.
pub fn own_commits(
    branch: &[LogSummaryEntry],
    target: &[LogSummaryEntry],
    held: ChangesetId,
    counted: Option<ChangesetId>,
) -> (Vec<ChangesetId>, Vec<ChangesetId>) {
    let mut below = history(branch, held);
    if let Some(c) = counted {
        below.extend(history(branch, c));
    }
    let landed: HashSet<ChangesetId> = target.iter().map(|e| e.id).collect();
    let own: Vec<&LogSummaryEntry> = branch
        .iter()
        .rev()
        .filter(|e| !below.contains(&e.id) && !landed.contains(&e.id))
        .collect();
    let merges = own
        .iter()
        .filter(|e| e.parents.len() > 1)
        .map(|e| e.id)
        .collect();
    (own.into_iter().map(|e| e.id).collect(), merges)
}

/// `s` as one word for a POSIX shell, and for zsh: as it is when every
/// character is plainly safe and it does not start with `-`, `=` (zsh's
/// `=cmd`) or `~`, else in single quotes.
pub fn sh_word(s: &str) -> String {
    let safe = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@%+=,".contains(c))
        && !s.starts_with(['-', '=', '~']);
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Where the new ref starts and what it is called, for the printed way out.
pub struct WayOut {
    /// A revision `leep switch -c NAME REV` takes: the target's ref name, or
    /// its head's id when the target is not a ref.
    pub from: String,
    /// A ref name not in use, if one of the tried names is free.
    pub name: Option<String>,
    /// Every tried name was answered as in use (not: a lookup failed).
    pub all_taken: bool,
}

impl WayOut {
    /// Look for a free name `BRANCH-2`, `BRANCH-3`, and so on. `target_ref`
    /// is the target's name when it is a ref; otherwise `head` is printed.
    pub fn find(
        client: &Client,
        branch: &str,
        target_ref: Option<&str>,
        head: ChangesetId,
    ) -> WayOut {
        let from = target_ref.map_or_else(|| head.to_string(), str::to_string);
        for n in 2..=FREE_NAME_TRIES + 1 {
            let name = format!("{branch}-{n}");
            match client.get_ref(&name) {
                Ok(r) if r.target.is_none() => {
                    return WayOut {
                        from,
                        name: Some(name),
                        all_taken: false,
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    return WayOut {
                        from,
                        name: None,
                        all_taken: false,
                    }
                }
            }
        }
        WayOut {
            from,
            name: None,
            all_taken: true,
        }
    }
}

/// The restack that copies a branch's own commits onto a new ref from the
/// target, as a refusal prints it; `more` (such as " --after ID") goes
/// before a closing comment, so the line still runs once NAME is filled in.
pub fn restack_line(out: &WayOut, more: &str) -> String {
    match &out.name {
        Some(n) => format!(
            "leep restack --onto {} --as {}{more}",
            sh_word(&out.from),
            sh_word(n)
        ),
        None => format!(
            "leep restack --onto {} --as NAME{more}   # NAME: a ref name not in use",
            sh_word(&out.from)
        ),
    }
}

/// "1 path is", "2 paths are".
fn paths_are(n: usize) -> String {
    if n == 1 {
        "1 path is".into()
    } else {
        format!("{n} paths are")
    }
}

/// The refusal for a [`Outcome::Risk`] or [`Outcome::Ambiguous`]: exit 5,
/// with the way out as commands to copy. `what` is the command's verb
/// ("merging main", "squashing review/x onto main"), `branch` and `target`
/// the names shown.
pub fn refusal(
    outcome: &Outcome,
    what: &str,
    branch: &str,
    target: &str,
    out: &WayOut,
) -> CliError {
    let (branch_name, target_name) = (one_line(branch), one_line(target));
    let branch_word = sh_word(branch);
    let (branch, target) = (&branch_name, &target_name);
    let list = |paths: &[String]| {
        let named: Vec<String> = paths
            .iter()
            .take(NAMED_PATHS)
            .map(|p| one_line(p))
            .collect();
        let more = paths.len().saturating_sub(named.len());
        if more > 0 {
            format!("{} and {more} more", named.join(", "))
        } else {
            named.join(", ")
        }
    };
    let new_ref = |rest: &str| match &out.name {
        Some(n) => format!("leep switch -c {} {}{rest}", sh_word(n), sh_word(&out.from)),
        None if out.all_taken => format!(
            "leep switch -c NAME {}{rest}   # NAME: a ref name not in use ({}-2 to {}-{} are)",
            sh_word(&out.from),
            branch,
            branch,
            FREE_NAME_TRIES + 1
        ),
        None => format!(
            "leep switch -c NAME {}{rest}   # NAME: a ref name not in use (no free name \
             could be looked up)",
            sh_word(&out.from)
        ),
    };
    match outcome {
        Outcome::Risk {
            squash,
            whole: true,
            lost,
            uncompared,
            ..
        } => {
            let mut said = format!(
                "{target} already holds all of {branch} as {} (one squash), so nothing \
                 needs merging",
                short(*squash)
            );
            if !lost.is_empty() {
                said.push_str(&format!(
                    "; {what} against the old base would bring back what {target} changed \
                     since in {}: {}",
                    plural(lost.len(), "path"),
                    list(lost)
                ));
            }
            if !uncompared.is_empty() {
                said.push_str(&format!(
                    "; {} too large to compare here, and {what} against the old base may \
                     bring back what {target} changed since in them: {}",
                    paths_are(uncompared.len()),
                    list(uncompared)
                ));
            }
            said.push_str(". Nothing changed");
            CliError::new(ErrorKind::Conflict, said).with_hint(format!(
                "go on from {target} with a new ref:\n  {}\nor bring {branch}'s files back on \
                 purpose with --against-old-base",
                new_ref("")
            ))
        }
        Outcome::Risk {
            squash,
            held,
            lost,
            uncompared,
            own,
            merges,
            ..
        } => {
            let mut said = format!(
                "{target} already holds {branch} up to {} as {} (one squash)",
                short(*held),
                short(*squash)
            );
            if !lost.is_empty() {
                said.push_str(&format!(
                    "; {what} would bring back what {branch} changed since in {}: {}",
                    plural(lost.len(), "path"),
                    list(lost)
                ));
            }
            if !uncompared.is_empty() {
                said.push_str(&format!(
                    "; {} too large to compare here, and {what} may lose what {branch} \
                     changed since in them: {}",
                    paths_are(uncompared.len()),
                    list(uncompared)
                ));
            }
            said.push_str(". Nothing changed");
            let restack = restack_line(out, "");
            let hint = if merges.is_empty() {
                format!(
                    "copy {branch}'s {} after {} onto a new ref from {target}, which leaves \
                     {branch} as it is:\n  {restack}\nor go on all the same with \
                     --against-old-base",
                    plural(own.len(), "commit"),
                    short(*held)
                )
            } else {
                let ids: Vec<String> = merges.iter().map(|m| short(*m)).collect();
                format!(
                    "copy {branch}'s own commits after {} onto a new ref from {target}; \
                     restack leaves out its merges ({}) when they only merged {target} or \
                     the lower ref, and stops on any other:\n  {restack}\nor go on all \
                     the same with --against-old-base",
                    short(*held),
                    ids.join(", ")
                )
            };
            CliError::new(ErrorKind::Conflict, said).with_hint(hint)
        }
        Outcome::Ambiguous => CliError::new(
            ErrorKind::Conflict,
            format!(
                "{target} and {branch} have equal trees in more than one place, with no \
                 pair newest on both: which of {branch}'s commits {target} holds as a squash \
                 cannot be told, and {what} might lose changes. Nothing changed"
            ),
        )
        .with_hint(format!(
            "name the last commit of {branch} whose changes {target} holds (`leep log \
             {branch_word}` lists them) as ID, and copy {branch}'s own commits after it onto a new \
             ref from {target}:\n  {}\nor start a new ref from {target} with\n  {}\nand \
             cherry-pick them, or go on all the same with --against-old-base",
            restack_line(out, " --after ID"),
            new_ref("")
        )),
        Outcome::Clear | Outcome::Held { .. } | Outcome::Unchecked(_) => {
            CliError::new(ErrorKind::Conflict, format!("{what}: nothing to refuse"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(n: u8, generation: u64, tree: u8) -> LogSummaryEntry {
        LogSummaryEntry {
            id: ChangesetId(Hash::of_blob(&[n])),
            parents: vec![],
            author: String::new(),
            timestamp: 0,
            message_first_line: String::new(),
            agent: Default::default(),
            files_changed: 0,
            generation,
            root_tree: Hash::of_blob(&[100 + tree]),
            path_at: None,
            renamed: None,
        }
    }

    fn id(n: u8) -> ChangesetId {
        ChangesetId(Hash::of_blob(&[n]))
    }

    #[test]
    fn a_restack_line_keeps_its_arguments_before_the_comment() {
        let named = WayOut {
            from: "main".into(),
            name: Some("review/b-2".into()),
            all_taken: false,
        };
        assert_eq!(
            restack_line(&named, " --after ID"),
            "leep restack --onto main --as review/b-2 --after ID"
        );
        // No free name: the arguments still come before the comment, so
        // the line runs once NAME is filled in.
        for all_taken in [false, true] {
            let none = WayOut {
                from: "main".into(),
                name: None,
                all_taken,
            };
            assert_eq!(
                restack_line(&none, " --after ID"),
                "leep restack --onto main --as NAME --after ID   # NAME: a ref name not in use"
            );
            assert_eq!(
                restack_line(&none, ""),
                "leep restack --onto main --as NAME   # NAME: a ref name not in use"
            );
        }
    }

    #[test]
    fn the_newest_pair_is_found_and_a_crossing_is_ambiguous() {
        let base = Hash::of_blob(&[100]);
        // Target: squash S (tree 2). Branch: B2 (tree 3), T (tree 2), A1 (tree 1).
        let target = [entry(10, 5, 2)];
        let branch = [entry(3, 4, 3), entry(2, 3, 2), entry(1, 2, 1)];
        assert_eq!(
            find_pair(base, &target, &branch),
            Pair::One {
                squash: id(10),
                held: id(2)
            }
        );
        // A target that reverted back to the base's tree holds nothing.
        assert_eq!(find_pair(base, &[entry(11, 6, 0)], &branch), Pair::None);
        // Two squashes below one branch: the newer pair counts.
        let target = [entry(12, 7, 3), entry(10, 5, 2)];
        assert_eq!(
            find_pair(base, &target, &branch),
            Pair::One {
                squash: id(12),
                held: id(3)
            }
        );
        // Newest on the target pairs with an older branch commit than another
        // match: no pair is newest on both.
        let target = [entry(12, 7, 1), entry(10, 5, 3)];
        assert_eq!(find_pair(base, &target, &branch), Pair::Ambiguous);
        // An empty commit on the branch has its parent's tree: the newer of
        // the two is the one held.
        let branch = [entry(4, 5, 2), entry(2, 3, 2), entry(1, 2, 1)];
        assert_eq!(
            find_pair(base, &[entry(10, 5, 2)], &branch),
            Pair::One {
                squash: id(10),
                held: id(4)
            }
        );
    }

    fn text(n: u8) -> Hash {
        Hash::of_blob(TEXTS[n as usize].as_bytes())
    }

    const TEXTS: [&str; 6] = [
        "l1\nl2\nl3\nl4\nl5\n",
        "l1\na1\nl3\nl4\nl5\n",
        "l1\na1-fixed\nl3\nl4\nl5\n",
        "l1\na1\nl3\nl4\nb5\n",
        "l1\nl2\nl3\nl4\nb5\n",
        "b\n",
    ];

    fn read(h: &Hash) -> Option<Vec<u8>> {
        TEXTS
            .iter()
            .find(|t| Hash::of_blob(t.as_bytes()) == *h)
            .map(|t| t.as_bytes().to_vec())
    }

    fn reg(n: u8) -> State {
        Some((FileKind::Regular, text(n)))
    }

    #[test]
    fn the_merge_decides_what_is_lost() {
        let (p, c) = (reg(0), reg(1));
        // c1: the branch edits another line; both merges give one file.
        assert_eq!(
            verdict(p, c, reg(3), c, &Texts::new(&read, u64::MAX)),
            Verdict::Safe
        );
        // c4: line 2 back as it was: against P the squash's line comes back.
        assert_eq!(
            verdict(p, c, reg(4), c, &Texts::new(&read, u64::MAX)),
            Verdict::Lost
        );
        // The branch edits the squash's own line further: against P that
        // conflicts, which is loud and loses nothing.
        assert_eq!(
            verdict(p, c, reg(2), c, &Texts::new(&read, u64::MAX)),
            Verdict::Safe
        );
        // A file the squashed branch added and the branch deleted.
        assert_eq!(
            verdict(None, reg(5), None, reg(5), &Texts::new(&read, u64::MAX)),
            Verdict::Lost
        );
        // A target that reverted the squash holds P: nothing to lose.
        assert_eq!(
            verdict(p, c, reg(4), p, &Texts::new(&read, u64::MAX)),
            Verdict::Safe
        );
        // A text not read is not compared.
        assert_eq!(
            verdict(p, c, reg(4), reg(3), &Texts::new(&|_| None, u64::MAX)),
            Verdict::NotCompared
        );
    }

    #[test]
    fn the_servers_line_merge_is_the_one_predicted() {
        // Both made line 3 the same, the squash also changed line 4, and
        // the branch put line 4 back. diffy alone calls that a conflict;
        // the server's merge is clean and drops the branch's line 4.
        let t = ["l3\nl4\nl5\n", "a3\na4\nl5\n", "a3\nl4\nl5\n"];
        let h = |n: usize| Hash::of_blob(t[n].as_bytes());
        let read = |x: &Hash| {
            t.iter()
                .find(|s| Hash::of_blob(s.as_bytes()) == *x)
                .map(|s| s.as_bytes().to_vec())
        };
        let r = |n: usize| Some((FileKind::Regular, h(n)));
        assert!(diffy::merge(t[0], t[2], t[1]).is_err());
        assert_eq!(
            verdict(r(0), r(1), r(2), r(1), &Texts::new(&read, u64::MAX)),
            Verdict::Lost
        );
    }

    #[test]
    fn a_mode_put_back_is_lost_like_a_line() {
        let a = Hash::of_blob(b"a");
        let b = Hash::of_blob(b"b");
        let p = Some((FileKind::Regular, a));
        let c = Some((FileKind::Executable, a));
        let tip = Some((FileKind::Regular, b));
        // Against P the target's mode change wins: 755 "b", not 644 "b".
        assert_eq!(
            merge3(p, tip, c, &Texts::new(&|_| None, u64::MAX)),
            Ok(Some((FileKind::Executable, b)))
        );
        assert_eq!(merge3(c, tip, c, &Texts::new(&|_| None, u64::MAX)), Ok(tip));
        assert_eq!(
            verdict(p, c, tip, c, &Texts::new(&|_| None, u64::MAX)),
            Verdict::Lost
        );
    }

    fn with_parents(mut e: LogSummaryEntry, parents: &[u8]) -> LogSummaryEntry {
        e.parents = parents.iter().map(|n| id(*n)).collect();
        e
    }

    #[test]
    fn own_commits_follow_ancestry_and_name_merges() {
        // A1 (1) <- C (2) <- B3 (4, a merge of 2 and the side commit 3) <- B5 (5).
        // The side commit 3 is older than C, and still the branch's own.
        let branch = [
            with_parents(entry(5, 6, 5), &[4]),
            with_parents(entry(4, 5, 4), &[2, 3]),
            with_parents(entry(2, 4, 2), &[1]),
            with_parents(entry(3, 3, 3), &[9]),
            with_parents(entry(1, 2, 1), &[9]),
        ];
        let (own, merges) = own_commits(&branch, &[], id(2), None);
        assert_eq!(own, vec![id(3), id(4), id(5)]);
        assert_eq!(merges, vec![id(4)]);
        // Without the merge, the list is the commits after C.
        let branch = [
            with_parents(entry(5, 4, 5), &[2]),
            with_parents(entry(2, 3, 2), &[1]),
            with_parents(entry(1, 2, 1), &[9]),
        ];
        assert_eq!(
            own_commits(&branch, &[], id(2), None),
            (vec![id(5)], vec![])
        );
    }

    #[test]
    fn own_commits_leave_out_a_counted_base_off_the_held_line() {
        // X1 (2, held by an equal tree) and A1 (1, the counted base) both
        // start at the plain base; M (3) merges them, B (4) follows.
        let branch = [
            with_parents(entry(4, 3, 4), &[3]),
            with_parents(entry(3, 2, 3), &[2, 1]),
            with_parents(entry(2, 1, 2), &[9]),
            with_parents(entry(1, 1, 1), &[9]),
        ];
        let (own, merges) = own_commits(&branch, &[], id(2), Some(id(1)));
        assert_eq!((own, merges), (vec![id(3), id(4)], vec![id(3)]));
        // Without the counted base, A1 would be copied as the branch's own.
        let (own, _) = own_commits(&branch, &[], id(2), None);
        assert_eq!(own, vec![id(1), id(3), id(4)]);
    }

    #[test]
    fn a_whole_branch_says_may_for_a_path_not_compared() {
        let whole = |lost: &[&str], uncompared: &[&str]| {
            let o = Outcome::Risk {
                squash: id(1),
                held: id(2),
                whole: true,
                lost: lost.iter().map(|p| p.to_string()).collect(),
                uncompared: uncompared.iter().map(|p| p.to_string()).collect(),
                own: vec![],
                merges: vec![],
            };
            let out = WayOut {
                from: "main".into(),
                name: Some("review/a-2".into()),
                all_taken: false,
            };
            refusal(&o, "merging", "review/a", "main", &out)
                .message()
                .to_string()
        };
        let m = whole(&["a.txt"], &["big.bin"]);
        assert!(
            m.contains("would bring back what main changed since in 1 path: a.txt;"),
            "{m}"
        );
        assert!(
            m.contains("1 path is too large to compare here, and merging against the old base may bring back what main changed since in them: big.bin. Nothing changed"),
            "{m}"
        );
        let m = whole(&[], &["big.bin", "big2.bin"]);
        assert!(m.contains("2 paths are too large"), "{m}");
        assert!(!m.contains("would bring back"), "{m}");
        assert!(m.contains("may bring back"), "{m}");
    }

    #[test]
    fn words_are_quoted_for_the_shell() {
        assert_eq!(sh_word("review/b-2"), "review/b-2");
        assert_eq!(sh_word("a&b;c$d(e"), "'a&b;c$d(e'");
        assert_eq!(sh_word("it's"), "'it'\\''s'");
        assert_eq!(sh_word("-x"), "'-x'");
        assert_eq!(sh_word("=ls"), "'=ls'");
        assert_eq!(sh_word("~x"), "'~x'");
        assert_eq!(sh_word("a=b"), "a=b");
        assert_eq!(sh_word(""), "''");
    }

    /// The price bounds the check's merges (figures in the module docs and
    /// CLI.md): `cargo test --release -p leep-cli --lib price_bounds_the_check
    /// -- --ignored --nocapture`.
    #[test]
    #[ignore = "a timing, run by hand in a release build"]
    fn price_bounds_the_check() {
        let lines = |n: usize, f: &dyn Fn(usize) -> String| -> String {
            (0..n).map(|i| f(i) + "\n").collect()
        };
        let time = |what: &str, p: &str, c: &str, tip: &str| {
            let texts: Vec<Vec<u8>> = [p, c, tip].iter().map(|t| t.as_bytes().to_vec()).collect();
            let read = |h: &Hash| texts.iter().find(|t| Hash::of_blob(t) == *h).cloned();
            let st = |t: &str| Some((FileKind::Regular, Hash::of_blob(t.as_bytes())));
            let started = std::time::Instant::now();
            let got = verdict(
                st(p),
                st(c),
                st(tip),
                st(c),
                &Texts::new(&read, CHECK_STEPS),
            );
            eprintln!(
                "{what}: {} MB each, {:?} in {:?}",
                p.len() >> 20,
                got,
                started.elapsed()
            );
            got
        };
        // The dearest merges the price lets through: every line changed on
        // both sides, at sizes around the budget.
        for n in [2_000usize, 4_000, 6_000, 8_000, 10_000, 12_000] {
            let p = lines(n, &|i| format!("l{i}"));
            let c = lines(n, &|i| format!("a{i}"));
            let tip = lines(n, &|i| format!("b{i}"));
            time(&format!("{n} lines all changed"), &p, &c, &tip);
        }
        // 200,000 lines, every line changed on both sides.
        let n = 200_000;
        let p = lines(n, &|i| format!("l{i}"));
        let c = lines(n, &|i| format!("a{i}"));
        let tip = lines(n, &|i| format!("b{i}"));
        assert_eq!(
            time("200,000 lines all changed", &p, &c, &tip),
            Verdict::NotCompared
        );
        // 10 MB, every line changed on both sides.
        let n = 10_000_000 / 50;
        let pad = "x".repeat(40);
        let p = lines(n, &|i| format!("{pad}{i:08}"));
        let c = lines(n, &|i| format!("{pad}a{i:07}"));
        let tip = lines(n, &|i| format!("{pad}b{i:07}"));
        assert_eq!(
            time("10 MB all changed", &p, &c, &tip),
            Verdict::NotCompared
        );
        // 10 MB, one line changed on each side, far apart: merged.
        let c = p.replacen(&format!("{pad}{:08}\n", 10), "a\n", 1);
        let tip = p.replacen(&format!("{pad}{:08}\n", n - 10), "b\n", 1);
        let tip = tip.replacen(&format!("{pad}{:08}\n", 10), "a\n", 1);
        assert_eq!(
            time("10 MB, two lines changed", &p, &c, &tip),
            Verdict::Safe
        );
        // The same with the squash's line put back by the branch: lost.
        let tip = p.replacen(&format!("{pad}{:08}\n", n - 10), "b\n", 1);
        assert_eq!(time("10 MB, a line put back", &p, &c, &tip), Verdict::Lost);
    }
}

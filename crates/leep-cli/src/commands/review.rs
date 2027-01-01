//! `leep review` and `leep reviews`: record verdicts and see what a changeset
//! still needs before it can land (ADR 0011).

use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use leep_core::api::{
    AddReviewRequest, AddReviewResponse, OriginStatus, PathReview, ReviewStatusResponse,
    ReviewsResponse,
};
use leep_core::review::Verdict;
use leep_core::{outln, ChangesetId};

use super::{paragraphs, print_json, Remote};
use crate::error::{exit, Result};
use crate::fmt::{one_line, plural, short, utc_time};

#[derive(Subcommand, Debug)]
pub enum ReviewCmd {
    /// Approve a changeset as the authenticated user, then say whether it
    /// may now land on the target ref or which paths still wait.
    Approve(ApproveArgs),
    /// Reject a changeset; an owner's rejection blocks it from landing.
    /// Says where that leaves it, as `approve` does.
    Reject(RejectArgs),
    /// Take back your earlier approval or rejection; it then counts as no review.
    Withdraw(ApproveArgs),
    /// Show, per changed path, who still has to approve (exit 1 if not
    /// approved; exit 0 once the ref already holds it). `--wait` polls until
    /// it is approved.
    Status(StatusArgs),
    /// List the reviews a changeset has.
    List(ListArgs),
    /// Ask for a review of a changeset before it lands (default reviewers:
    /// the owners of the paths still pending).
    Request(super::review_request::RequestArgs),
    /// List the review requests waiting for you (--mine: the ones you made).
    Inbox(super::review_request::InboxArgs),
    /// Withdraw a review request you made.
    Cancel(super::review_request::CancelArgs),
    /// Everything a reviewer needs in one place: the changeset's requests,
    /// message and author, each file's review status, and the diff stat
    /// (`--diff` for the whole diff).
    Show(super::review_show::ShowArgs),
}

#[derive(Args, Debug)]
pub struct ApproveArgs {
    /// A review request (`#N`, or `N` when such a request exists) or a
    /// changeset: id, ref name, or `@` for the working copy base. Without
    /// it, the head of `--ref`.
    #[arg(required_unless_present = "target_ref")]
    pub rev: Option<String>,
    /// Optional comment; repeat for more paragraphs.
    #[arg(short = 'm', long, value_name = "MESSAGE")]
    pub message: Vec<String>,
    /// With a revision: the ref to report the review status on. Without
    /// one: the ref whose head is reviewed. The default status ref is the
    /// one the changeset's review request names, else the working copy's.
    /// The verdict itself holds for every ref.
    #[arg(long = "ref")]
    pub target_ref: Option<String>,
    /// `approve` only: approve just this changeset. By default, when the
    /// ref is known (a review request's, or `--ref`), approve also every
    /// changeset below it that a land would add (stack entries, merges),
    /// since the land needs them all approved.
    #[arg(long)]
    pub tip_only: bool,
}

#[derive(Args, Debug)]
pub struct RejectArgs {
    /// A review request (`#N`, or `N` when such a request exists) or a
    /// changeset: id, ref name, or `@` for the working copy base. Without
    /// it, the head of `--ref`.
    #[arg(required_unless_present = "target_ref")]
    pub rev: Option<String>,
    /// Why it is rejected; repeat for more paragraphs.
    #[arg(short = 'm', long, value_name = "MESSAGE", required = true)]
    pub message: Vec<String>,
    /// As for `approve`: the status ref with a revision, the reviewed ref
    /// without one.
    #[arg(long = "ref")]
    pub target_ref: Option<String>,
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    pub rev: String,
    /// Ref whose owners and head to judge against (default: the target ref).
    #[arg(long = "ref")]
    pub target_ref: Option<String>,
    /// Ask again, less and less often, until it is approved (exit 0), a
    /// path is rejected (exit 1) or SECS pass (exit 7). Default 3600; 0
    /// waits without limit. `--wait SECS` works too.
    #[arg(
        long,
        value_name = "SECS",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "3600",
        value_parser = crate::cli::parse_secs
    )]
    pub wait: Option<u64>,
    /// List every path. Without it, a changeset with more than ten paths
    /// waiting lists the first ten and counts the rest (`--json` always
    /// lists every path).
    #[arg(long)]
    pub all: bool,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    pub rev: String,
}

pub fn run(r: &Remote, cmd: &ReviewCmd) -> Result<i32> {
    match cmd {
        ReviewCmd::Approve(a) => verdict(
            r,
            a.rev.as_deref(),
            a.target_ref.as_deref(),
            Verdict::Approve,
            paragraphs(&a.message),
            !a.tip_only,
        ),
        ReviewCmd::Reject(a) => verdict(
            r,
            a.rev.as_deref(),
            a.target_ref.as_deref(),
            Verdict::Reject,
            paragraphs(&a.message),
            false,
        ),
        ReviewCmd::Withdraw(a) => verdict(
            r,
            a.rev.as_deref(),
            a.target_ref.as_deref(),
            Verdict::Withdrawn,
            paragraphs(&a.message),
            false,
        ),
        ReviewCmd::Status(a) => status(r, a),
        ReviewCmd::List(a) => list(r, a),
        ReviewCmd::Request(a) => super::review_request::request(r, a),
        ReviewCmd::Inbox(a) => super::review_request::inbox(r, a),
        ReviewCmd::Cancel(a) => super::review_request::cancel(r, a),
        ReviewCmd::Show(a) => super::review_show::show(r, a),
    }
}

fn verdict(
    r: &Remote,
    rev: Option<&str>,
    target: Option<&str>,
    v: Verdict,
    comment: Option<String>,
    whole_range: bool,
) -> Result<i32> {
    // Without a revision, `--ref` names what is reviewed, not where.
    let (rev, target) = match rev {
        Some(rev) => (rev, target),
        None => (
            target.expect("clap requires --ref without a revision"),
            None,
        ),
    };
    let (id, asked) = super::review_show::resolve_request_or_rev(r, rev)?;
    let (target, known) = verdict_ref(r, id, target, asked.as_ref());
    let review = AddReviewRequest {
        verdict: v,
        comment: comment.unwrap_or_default(),
        reviewer: None,
        source: None,
    };
    let resp = r.client.add_review(&id, &review)?;
    // The rest of what a land would add, only where the ref is known: the
    // reviewer's own working copy ref may hold less than the request's.
    let below = if whole_range && known && resp.on_refs.is_empty() {
        approve_below(r, id, &target, &review, &resp.reviewer)
    } else {
        Below::default()
    };
    // Without a ref known for the range, only `id` itself was approved:
    // what a land would add below it may still wait. Looked up with the
    // tip's own status, within one bound.
    let look_below = v == Verdict::Approve && whole_range && !known && resp.on_refs.is_empty();
    let code = if below.failed.is_empty() { 0 } else { 1 };
    if r.json {
        let left = if look_below {
            follow_up(r, id, &target, &resp.reviewer).1
        } else {
            Left::NotAsked
        };
        let mut out =
            serde_json::to_value(&resp).map_err(|e| crate::error::CliError::user(e.to_string()))?;
        if !below.is_empty() {
            out["range"] = serde_json::to_value(&below)
                .map_err(|e| crate::error::CliError::user(e.to_string()))?;
        }
        if let Some(v) = left.json(&target) {
            out["unapproved_below"] = v;
        }
        print_json(&out)?;
    } else {
        let word = match v {
            Verdict::Approve => "Approved",
            Verdict::Reject => "Rejected",
            Verdict::Withdrawn => "Withdrew review of",
        };
        outln!("{word} {} as {}", short(id), one_line(&resp.reviewer));
        for line in verdict_notes(v, &resp) {
            outln!("{line}");
        }
        for line in below_lines(&below, &target) {
            outln!("{line}");
        }
        for (c, e) in &below.failed {
            eprintln!("leep: could not approve {}: {e}", short(*c));
        }
        // Only a hint: the verdict is recorded whatever this says. Where it
        // already landed, the land is past and the status says nothing new.
        if resp.on_refs.contains(&target) {
            return Ok(code);
        }
        let (st, left) = if look_below {
            follow_up(r, id, &target, &resp.reviewer)
        } else {
            (
                r.client
                    .for_an_extra()
                    .review_status(&id, &target)
                    .map_err(|e| e.message().to_string()),
                Left::NotAsked,
            )
        };
        match &st {
            Ok(st) => {
                let lines = match &left {
                    // Not "now approved": that would read as the branch.
                    Left::Unapproved(_) if st.approved => Vec::new(),
                    // Nor while a changeset below is still unapproved.
                    _ if st.approved && !below.failed.is_empty() => Vec::new(),
                    _ => verdict_follow_up(st),
                };
                for line in lines {
                    outln!("{line}");
                }
            }
            Err(e) => eprintln!(
                "(could not read the review status on {}: {})",
                one_line(&target),
                one_line(e)
            ),
        }
        // What the tip is, only as its status says; nothing when unread.
        for line in left.lines(id, &target, st.as_ref().ok().map(|st| st.approved)) {
            outln!("{line}");
        }
    }
    Ok(code)
}

/// The most time the look below an approved tip, with the tip's own
/// status, may take: it follows every plain approval and every squash
/// refused for review, so a slow or failing server must not hold either
/// up. Past it, the rest is "not checked".
pub(crate) const LOOKUP_BOUND: Duration = Duration::from_secs(4);

/// Status requests of a look below an approved tip that run at once.
const LOOKUP_THREADS: usize = 8;

/// `job` on its own thread, with a client that does not wait out a busy
/// server, for at most [`LOOKUP_BOUND`]; `Err` past it. The thread is left
/// to finish or die with the command: nothing waits for it.
fn bounded<T: Send + 'static>(
    r: &Remote,
    job: impl FnOnce(&Remote) -> T + Send + 'static,
) -> std::result::Result<T, String> {
    let client = r.client.clone().with_refusal_retries(false);
    let cache = r.cache.clone();
    let (base, target_ref, json) = (r.base, r.target_ref.to_string(), r.json);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = Remote {
            client: &client,
            cache: &cache,
            base,
            target_ref: &target_ref,
            json,
        };
        let _ = tx.send(job(&r));
    });
    rx.recv_timeout(LOOKUP_BOUND)
        .map_err(|_| format!("no answer within {}s", LOOKUP_BOUND.as_secs()))
}

/// After approving `tip` alone: its status on `target` and what a land
/// there adds below it, within [`LOOKUP_BOUND`] together. `me` is the
/// approver, whose own earlier rejection the approval replaced.
fn follow_up(
    r: &Remote,
    tip: ChangesetId,
    target: &str,
    me: &str,
) -> (std::result::Result<ReviewStatusResponse, String>, Left) {
    let (target_owned, me) = (target.to_string(), me.to_string());
    let looked = bounded(r, move |r| {
        let st = r
            .client
            .review_status(&tip, &target_owned)
            .map_err(|e| e.message().to_string());
        if matches!(&st, Ok(st) if st.review_required == Some(false)) {
            return (st, Left::NotAsked);
        }
        let left = match unapproved_in(r, tip, &target_owned, false, Some(&me)) {
            Ok(u) if u.is_empty() => Left::NotAsked,
            Ok(u) => Left::Unapproved(u),
            Err(why) => Left::Unchecked(why),
        };
        (st, left)
    });
    looked.unwrap_or_else(|why| (Err(why.clone()), Left::Unchecked(why)))
}

/// What a land onto the ref adds below a changeset approved on its own,
/// and is not approved there.
pub(crate) enum Left {
    /// Not looked at: not an approval of the tip alone, or the ref
    /// requires no review.
    NotAsked,
    Unapproved(Unapproved),
    /// The lookup failed, with why.
    Unchecked(String),
}

impl Left {
    /// `tip_approved`: the tip's own status, `None` when it was not read;
    /// the lines say the tip is approved only when it is.
    fn lines(&self, tip: ChangesetId, target: &str, tip_approved: Option<bool>) -> Vec<String> {
        let target = one_line(target);
        let approved = tip_approved == Some(true);
        let below = if approved {
            "below it".to_string()
        } else {
            format!("below {}", short(tip))
        };
        match self {
            Left::NotAsked => Vec::new(),
            Left::Unapproved(u) => {
                let mut out = Vec::new();
                if approved {
                    out.push(format!(
                        "{} itself is now approved for {target}, not the changesets below it",
                        short(tip)
                    ));
                }
                if !u.waiting.is_empty() {
                    let ids = &u.waiting;
                    out.push(format!(
                        "{} {below} that a land onto {target} adds {} not approved: {}",
                        plural(ids.len(), "changeset"),
                        if ids.len() == 1 { "is" } else { "are" },
                        ids_text(ids)
                    ));
                    out.push(format!(
                        "read them with `leep review show {} --ref {target}`; `leep review \
                         approve {} --ref {target}` approves them too",
                        short(tip),
                        short(tip)
                    ));
                }
                if !u.blocked.is_empty() {
                    out.push(format!(
                        "{} {below} that a land onto {target} adds {} blocked whatever is \
                         approved: {}",
                        plural(u.blocked.len(), "changeset"),
                        if u.blocked.len() == 1 {
                            "stays"
                        } else {
                            "stay"
                        },
                        blocked_text(&u.blocked)
                    ));
                }
                out
            }
            Left::Unchecked(why) => vec![if approved {
                format!(
                    "{} itself is approved; the changesets below it that a land onto {target} \
                     adds were not checked ({})",
                    short(tip),
                    one_line(why)
                )
            } else {
                format!(
                    "the changesets {below} that a land onto {target} adds were not checked ({})",
                    one_line(why)
                )
            }],
        }
    }

    fn json(&self, target: &str) -> Option<serde_json::Value> {
        match self {
            Left::NotAsked => None,
            Left::Unapproved(u) => Some(serde_json::json!({
                "ref": target,
                "changesets": u.waiting,
                "count": u.waiting.len(),
                "blocked": u.blocked_json(),
            })),
            Left::Unchecked(why) => Some(serde_json::json!({ "ref": target, "unchecked": why })),
        }
    }
}

/// Why a changeset stays blocked whatever is approved.
pub(crate) enum Blocked {
    /// A standing rejection by these reviewers.
    Rejected(Vec<String>),
    /// The ref refuses it whatever its reviews say (review status
    /// `refused`).
    Refused(String),
}

/// The changesets a land adds that are not approved, newest first.
#[derive(Default)]
pub(crate) struct Unapproved {
    /// Those an approval clears.
    pub waiting: Vec<ChangesetId>,
    /// Those an approval does not clear.
    pub blocked: Vec<(ChangesetId, Blocked)>,
}

impl Unapproved {
    pub(crate) fn is_empty(&self) -> bool {
        self.waiting.is_empty() && self.blocked.is_empty()
    }

    pub(crate) fn blocked_json(&self) -> serde_json::Value {
        self.blocked
            .iter()
            .map(|(c, b)| match b {
                Blocked::Rejected(by) => serde_json::json!({ "changeset": c, "rejected_by": by }),
                Blocked::Refused(why) => serde_json::json!({ "changeset": c, "refused": why }),
            })
            .collect()
    }
}

/// The most ids [`ids_text`] shows.
const IDS_SHOWN: usize = 5;

/// `a, b, c (+2 more)` in short ids.
pub(crate) fn ids_text(ids: &[ChangesetId]) -> String {
    let shown: Vec<String> = ids.iter().take(IDS_SHOWN).map(|c| short(*c)).collect();
    match ids.len().saturating_sub(IDS_SHOWN) {
        0 => shown.join(", "),
        n => format!("{} (+{n} more)", shown.join(", ")),
    }
}

/// `a (rejected by bob), b (refused: why)`, as [`ids_text`] bounds it.
pub(crate) fn blocked_text(blocked: &[(ChangesetId, Blocked)]) -> String {
    let shown: Vec<String> = blocked
        .iter()
        .take(IDS_SHOWN)
        .map(|(c, b)| match b {
            Blocked::Rejected(by) => {
                format!("{} (rejected by {})", short(*c), one_line(&by.join(", ")))
            }
            Blocked::Refused(why) => format!("{} (refused: {})", short(*c), one_line(why)),
        })
        .collect();
    match blocked.len().saturating_sub(IDS_SHOWN) {
        0 => shown.join(", "),
        n => format!("{} (+{n} more)", shown.join(", ")),
    }
}

/// The changesets a land of `tip` onto `target` adds (with the tip itself
/// when `with_tip`) that are not approved there, within [`LOOKUP_BOUND`];
/// `Err` says why they could not be read. A rejection by `me` does not
/// block: an approval by `me` replaces it.
pub(crate) fn unapproved(
    r: &Remote,
    tip: ChangesetId,
    target: &str,
    with_tip: bool,
    me: Option<&str>,
) -> std::result::Result<Unapproved, String> {
    let (target, me) = (target.to_string(), me.map(str::to_string));
    bounded(r, move |r| {
        unapproved_in(r, tip, &target, with_tip, me.as_deref())
    })?
}

/// [`unapproved`] without the bound, the statuses asked in parallel.
fn unapproved_in(
    r: &Remote,
    tip: ChangesetId,
    target: &str,
    with_tip: bool,
    me: Option<&str>,
) -> std::result::Result<Unapproved, String> {
    let range =
        super::review_range::landing_range(r, tip, target).map_err(|e| e.message().to_string())?;
    if range.truncated {
        return Err(format!(
            "a land onto {target} would add more than {} changesets",
            super::review_range::RANGE_CAP
        ));
    }
    let ids: Vec<ChangesetId> = range
        .entries
        .iter()
        .filter(|e| with_tip || e.id != tip)
        .map(|e| e.id)
        .collect();
    let per = ids.len().div_ceil(LOOKUP_THREADS).max(1);
    let statuses: Vec<_> = std::thread::scope(|s| {
        let running: Vec<_> = ids
            .chunks(per)
            .map(|chunk| {
                s.spawn(move || {
                    chunk
                        .iter()
                        .map(|id| r.client.review_status(id, target))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        running
            .into_iter()
            .flat_map(|h| h.join().expect("a status thread panicked"))
            .collect()
    });
    let mut out = Unapproved::default();
    for (id, st) in ids.into_iter().zip(statuses) {
        let st = st.map_err(|e| e.message().to_string())?;
        if st.approved {
            continue;
        }
        if let Some(why) = st.refused {
            out.blocked.push((id, Blocked::Refused(why)));
            continue;
        }
        let mut by: Vec<String> = st
            .paths
            .iter()
            .filter(|p| p.rule == "rejected")
            .flat_map(|p| p.rejected_by.iter().cloned())
            .filter(|n| Some(n.as_str()) != me)
            .collect();
        by.sort();
        by.dedup();
        if by.is_empty() {
            out.waiting.push(id);
        } else {
            out.blocked.push((id, Blocked::Rejected(by)));
        }
    }
    Ok(out)
}

/// What `review approve` did below the changeset it was given.
#[derive(Debug, Default, serde::Serialize)]
pub struct Below {
    /// Approved now, newest first.
    pub approved: Vec<ChangesetId>,
    /// Already approved (by anyone, or needing no review): left alone.
    pub already: Vec<ChangesetId>,
    /// Refused by the server, with why (such as the reviewer's own change).
    pub failed: Vec<(ChangesetId, String)>,
    /// Why nothing below was looked at, when something stopped it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

impl Below {
    fn is_empty(&self) -> bool {
        self.approved.is_empty()
            && self.already.is_empty()
            && self.failed.is_empty()
            && self.skipped.is_none()
    }
}

/// Approve every changeset below `tip` that a land onto `target` would add
/// and that is not approved yet, with the tip's comment. A land policy
/// judges each of them (ADR 0011); approving only the tip left a stack or
/// a merged branch refused, or on an unprotected ref unreviewed. `me` is
/// the reviewer as the server named it for the tip.
fn approve_below(
    r: &Remote,
    tip: ChangesetId,
    target: &str,
    review: &AddReviewRequest,
    me: &str,
) -> Below {
    let mut out = Below::default();
    let range = match super::review_range::landing_range(r, tip, target) {
        Ok(g) => g,
        Err(e) => {
            out.skipped = Some(format!(
                "could not read what a land onto {target} would add ({}); approved only {}",
                e.message(),
                short(tip)
            ));
            return out;
        }
    };
    if range.truncated {
        out.skipped = Some(format!(
            "a land onto {target} would add more than {} changesets; approved only {}: \
             approve the others by id",
            super::review_range::RANGE_CAP,
            short(tip)
        ));
        return out;
    }
    for e in range.below(tip) {
        if let Ok(st) = r.client.review_status(&e.id, target) {
            if st.approved {
                out.already.push(e.id);
                continue;
            }
        }
        match r.client.add_review(&e.id, review) {
            Ok(_) => out.approved.push(e.id),
            Err(err) if err.unsure().is_some() && approved_by(r, e.id, me) => {
                out.approved.push(e.id)
            }
            Err(err) => out.failed.push((e.id, err.message().to_string())),
        }
    }
    out
}

/// Whether `id` holds an approval by `me`, read once: after an approval
/// that may have been stored (its answer lost, or a server error), whether
/// the server recorded it.
fn approved_by(r: &Remote, id: ChangesetId, me: &str) -> bool {
    r.client.reviews(&id).is_ok_and(|x| approves(&x, me))
}

/// Whether `x` holds an approval by `me` stored for the changeset asked
/// about: one carried from another changeset, or another's reviews listed
/// `via`, is not the approval that was sent.
fn approves(x: &ReviewsResponse, me: &str) -> bool {
    x.via.is_none()
        && x.reviews.iter().any(|v| {
            v.carried_from.is_none()
                && v.review.reviewer == me
                && v.review.verdict == Verdict::Approve
        })
}

/// Lines built from the server's names and reasons, each meant as one
/// line, made safe to print whole ([`one_line`]): leep's own words in them
/// hold no control character, so only the server's text changes.
fn plain(lines: Vec<String>) -> Vec<String> {
    lines.into_iter().map(|l| one_line(&l)).collect()
}

/// What `review approve` says about the changesets below the tip.
pub fn below_lines(b: &Below, target: &str) -> Vec<String> {
    let mut out = Vec::new();
    let ids = |v: &[ChangesetId]| v.iter().map(|c| short(*c)).collect::<Vec<_>>().join(", ");
    if !b.approved.is_empty() {
        out.push(format!(
            "Also approved {} below it that a land onto {target} adds: {}",
            plural(b.approved.len(), "changeset"),
            ids(&b.approved)
        ));
    }
    if !b.already.is_empty() {
        out.push(format!(
            "({} below it already approved: {})",
            plural(b.already.len(), "changeset"),
            ids(&b.already)
        ));
    }
    if !b.failed.is_empty() {
        out.push(format!(
            "{} below it could not be approved, so the land still waits on {}",
            plural(b.failed.len(), "changeset"),
            if b.failed.len() == 1 { "it" } else { "them" }
        ));
    }
    if let Some(why) = &b.skipped {
        out.push(format!("({why})"));
    }
    plain(out)
}

/// The ref a verdict's follow-up status is judged on: `--ref`, else the ref
/// of the review request named or of one open for the changeset, else the
/// working copy's. A request knows where its changeset is meant to land;
/// the reviewer's own working copy usually tracks something else, and
/// judging there named the wrong ref.
///
/// The flag says whether the ref came from `--ref` or a request rather
/// than the working copy: only then is it known to be where the change
/// lands.
fn verdict_ref(
    r: &Remote,
    id: ChangesetId,
    given: Option<&str>,
    asked: Option<&leep_core::api::ReviewRequestEntry>,
) -> (String, bool) {
    if let Some(t) = given {
        return (t.to_string(), true);
    }
    if let Some(e) = asked {
        return (e.request.target_ref.clone(), true);
    }
    // Best effort: a server without requests has none.
    match r
        .client
        .review_requests(&[("changeset", id.to_string())])
        .ok()
        .and_then(|all| pick_request_ref(&all.requests, r.target_ref))
    {
        Some(t) => (t, true),
        None => (r.target_ref.to_string(), false),
    }
}

/// Of the requests for one changeset, the ref to judge on: the working
/// copy's own when a request names it, else the newest request's.
pub fn pick_request_ref(
    requests: &[leep_core::api::ReviewRequestEntry],
    own: &str,
) -> Option<String> {
    use leep_core::review_request::ReviewRequestState;
    let open: Vec<_> = requests
        .iter()
        .filter(|e| e.request.state == ReviewRequestState::Open)
        .collect();
    if open.iter().any(|e| e.request.target_ref == own) {
        return Some(own.to_string());
    }
    open.iter()
        .max_by_key(|e| e.request.id)
        .map(|e| e.request.target_ref.clone())
}

/// What the verdict's answer adds: that the changeset already landed, and
/// which originals the same word was written on.
pub fn verdict_notes(v: Verdict, resp: &AddReviewResponse) -> Vec<String> {
    let mut out = Vec::new();
    if !resp.on_refs.is_empty() {
        out.push(format!(
            "already on {}: verdicts now only affect copies (cherry-picks, rebases)",
            resp.on_refs.join(", ")
        ));
    }
    let done = match v {
        Verdict::Reject => "rejected",
        _ => "withdrawn",
    };
    for x in &resp.taken_back {
        out.push(format!(
            "also {done} on {} (your approval of it carried here)",
            short(*x)
        ));
    }
    plain(out)
}

pub fn status(r: &Remote, args: &StatusArgs) -> Result<i32> {
    let id = r.resolve(&args.rev)?;
    let target = args.target_ref.as_deref().unwrap_or(r.target_ref);
    if let Some(secs) = args.wait {
        return wait_listing(r, id, target, &Backoff::waiting(secs), args.all);
    }
    let resp = r.client.review_status(&id, target)?;
    report(r, &resp, args.all)?;
    if !r.json && args.target_ref.is_none() {
        if let Some(note) = other_ref_note(&resp) {
            eprintln!("{note}");
        }
    }
    Ok(status_exit(&resp))
}

/// When the ref judged is the working copy's target and not the default
/// ref (a review ref, say): the status is about that ref, which may need
/// no review at all, so name the command for the default ref.
fn other_ref_note(resp: &ReviewStatusResponse) -> Option<String> {
    let default = super::clone::DEFAULT_REF;
    (resp.target_ref != default && (!resp.approved || landed(resp))).then(|| {
        format!(
            "note: judged for {}, this working copy's target; for {default}: \
                 `leep review status {} --ref {default}`",
            one_line(&resp.target_ref),
            short(resp.changeset)
        )
    })
}

fn report(r: &Remote, resp: &ReviewStatusResponse, all: bool) -> Result<()> {
    if r.json {
        print_json(resp)?;
    } else {
        // Its parent is where a carried origin was rebased onto; best effort.
        let onto = resp
            .origins
            .iter()
            .any(|o| o.carried)
            .then(|| r.cache.changeset(r.client, &resp.changeset).ok())
            .flatten()
            .and_then(|info| info.changeset.parents.first().copied());
        let reasons = reasons_if_rejected(r, resp);
        for line in status_lines_with(resp, onto, &reasons, all) {
            outln!("{line}");
        }
    }
    Ok(())
}

/// A predicate: "not approved" is exit 1, not an error (ADR 0034). A
/// changeset the ref already holds has nothing left to wait for. A ref
/// whose land does not judge reviews changes nothing here: the verdict is
/// still the reviewers' answer, which whoever asked for it waits for.
fn status_exit(resp: &ReviewStatusResponse) -> i32 {
    if resp.approved || landed(resp) {
        exit::OK
    } else {
        exit::USER
    }
}

/// The note for a ref whose land does not wait for reviews (an older
/// server does not say). The verdict beside it is still the reviewers'.
pub fn no_review_required(resp: &ReviewStatusResponse) -> Option<String> {
    (resp.review_required == Some(false) && !landed(resp)).then(|| {
        format!(
            "{} requires no review: a land there does not wait for one",
            one_line(&resp.target_ref)
        )
    })
}

fn landed(resp: &ReviewStatusResponse) -> bool {
    resp.on_refs.contains(&resp.target_ref)
}

fn rejected(resp: &ReviewStatusResponse) -> bool {
    resp.paths.iter().any(|p| p.rule == "rejected")
}

/// The first path none of whose owners can approve it now: waiting cannot
/// help (only a write token is told).
fn unapprovable(resp: &ReviewStatusResponse) -> Option<&PathReview> {
    resp.paths
        .iter()
        .find(|p| p.rule == "pending" && p.approvable == Some(false))
}

/// How `--wait` paces its questions: the first after `first`, each later
/// one twice as late, never more than `max` apart, for at most `limit`.
#[derive(Clone, Debug)]
pub struct Backoff {
    pub first: Duration,
    pub max: Duration,
    /// `None` waits without limit.
    pub limit: Option<Duration>,
}

impl Backoff {
    /// `--wait=SECS`: 0 means no limit.
    pub fn waiting(secs: u64) -> Backoff {
        Backoff {
            first: Duration::from_secs(2),
            max: Duration::from_secs(60),
            limit: (secs > 0).then(|| Duration::from_secs(secs)),
        }
    }
}

/// Ask for the review status of `id` on `target` until it is approved or
/// the ref holds it (0), a path is rejected (1, at once: someone has to act
/// first) or the limit passes (7, nothing yet). Prints the last status
/// either way.
pub fn wait(r: &Remote, id: ChangesetId, target: &str, b: &Backoff) -> Result<i32> {
    wait_listing(r, id, target, b, false)
}

/// [`wait`], listing every path in the status it prints with `all`.
fn wait_listing(r: &Remote, id: ChangesetId, target: &str, b: &Backoff, all: bool) -> Result<i32> {
    let start = Instant::now();
    let mut delay = b.first;
    let mut said = false;
    loop {
        let resp = r.client.review_status(&id, target)?;
        let done = resp.approved || landed(&resp);
        if done || rejected(&resp) || unapprovable(&resp).is_some() {
            report(r, &resp, all)?;
            if !done {
                if rejected(&resp) {
                    eprintln!("stopped waiting: {} was rejected for {target}", short(id));
                } else if let Some(p) = unapprovable(&resp) {
                    eprintln!(
                        "stopped waiting: none of the owners of {} can approve it now",
                        one_line(p.path.as_str())
                    );
                }
            }
            return Ok(status_exit(&resp));
        }
        let left = b.limit.map(|l| l.saturating_sub(start.elapsed()));
        if left == Some(Duration::ZERO) {
            report(r, &resp, all)?;
            eprintln!(
                "timed out after {}s waiting for approval of {} for {target}",
                start.elapsed().as_secs(),
                short(id)
            );
            return Ok(exit::NOTHING_YET);
        }
        if !said {
            said = true;
            if let Some(line) = no_review_required(&resp) {
                eprintln!("{line}");
            }
            let pending = resp.paths.iter().filter(|p| p.rule == "pending").count();
            eprintln!(
                "waiting for approval of {} for {target} ({} pending{})...",
                short(id),
                plural(pending, "path"),
                match b.limit {
                    Some(l) => format!(", up to {}s", l.as_secs()),
                    None => String::new(),
                }
            );
        }
        std::thread::sleep(left.map_or(delay, |l| l.min(delay)));
        delay = (delay * 2).min(b.max);
    }
}

pub fn list(r: &Remote, args: &ListArgs) -> Result<i32> {
    let id = r.resolve(&args.rev)?;
    let resp = r.client.reviews(&id)?;
    if r.json {
        print_json(&resp)?;
    } else {
        for line in review_lines(id, &resp) {
            outln!("{line}");
        }
    }
    Ok(0)
}

/// Human-readable review status, one line per changed path, then how to
/// see the change. The server's rule names stay in `--json`; here each path
/// says what satisfied it or what it still needs.
pub fn status_lines(resp: &ReviewStatusResponse) -> Vec<String> {
    status_lines_onto(resp, None)
}

/// [`status_lines`], naming `onto` (the changeset's parent) as the base a
/// carried origin was rebased onto.
pub fn status_lines_onto(resp: &ReviewStatusResponse, onto: Option<ChangesetId>) -> Vec<String> {
    status_lines_with(resp, onto, &[], false)
}

/// Most waiting paths a land's refusal, `review status` and a verdict's
/// follow-up list before they count the rest: the first land of a whole
/// tree waits on every one of its paths.
pub(crate) const WAITING_LISTED: usize = 10;

/// A waiting path a person must see even when the list is cut: one that
/// is rejected (a review that cannot be read counts as a rejection) or
/// that none of its owners can approve now.
fn must_see(p: &PathReview) -> bool {
    p.rule == "rejected" || p.approvable == Some(false)
}

/// The line after the waiting paths listed: how many more wait, true of
/// each kind (rejected ones and those no owner can approve now counted
/// apart), how many need nothing more, and the command that lists them
/// all.
fn more_waiting_line(
    left: &[&PathReview],
    settled: usize,
    id: ChangesetId,
    target_ref: &str,
) -> String {
    let more = left.len();
    let rejected = left.iter().filter(|p| p.rule == "rejected").count();
    let stuck = left.iter().filter(|p| p.approvable == Some(false)).count();
    let what = if rejected == 0 && stuck == 0 {
        if more == 1 {
            "1 more path needs review".to_string()
        } else {
            format!("{more} more paths need review")
        }
    } else if more == 1 {
        let why = match (rejected, stuck) {
            (1, 1) => "rejected, and none of its owners can approve it now",
            (1, _) => "rejected",
            _ => "none of its owners can approve it now",
        };
        format!("1 more path waits: {why}")
    } else {
        let mut kinds = Vec::new();
        if rejected > 0 {
            kinds.push(format!("{rejected} of them rejected"));
        }
        if stuck > 0 {
            kinds.push(format!(
                "{stuck} that {} can approve now",
                if stuck == 1 {
                    "none of its owners"
                } else {
                    "none of their owners"
                }
            ));
        }
        format!("{more} more paths wait, {}", kinds.join(" and "))
    };
    let settled = match settled {
        0 => String::new(),
        1 => ", and 1 more needs nothing more".to_string(),
        n => format!(", and {n} more need nothing more"),
    };
    format!(
        "  ... and {what}{settled} (`leep review status {} --ref {} --all` lists every path)",
        short(id),
        one_line(target_ref)
    )
}

/// The waiting paths a land's refusal, `review status` and a verdict's
/// follow-up list, and the line counting the rest: with `all` or up to
/// [`WAITING_LISTED`] waiting, every one in the server's order; else the
/// first that many, those a person must see ([`must_see`]) first, each
/// group in the server's order. One function, so the three never differ.
pub(crate) fn waiting_rows(
    resp: &ReviewStatusResponse,
    all: bool,
) -> (Vec<&PathReview>, Option<String>) {
    let waiting: Vec<&PathReview> = resp
        .paths
        .iter()
        .filter(|p| path_state(p).0 != "ok")
        .collect();
    if all || waiting.len() <= WAITING_LISTED {
        return (waiting, None);
    }
    let (first, rest): (Vec<&PathReview>, Vec<&PathReview>) =
        waiting.iter().partition(|p| must_see(p));
    let mut rows: Vec<&PathReview> = first.into_iter().chain(rest).collect();
    let left = rows.split_off(WAITING_LISTED);
    let settled = resp.paths.len() - waiting.len();
    let more = more_waiting_line(&left, settled, resp.changeset, &resp.target_ref);
    (rows, Some(more))
}

/// [`status_lines_onto`] with the rejecters' reasons (reviewer, comment,
/// as [`reject_reasons`] gives them) after the paths they reject.
pub fn status_lines_with(
    resp: &ReviewStatusResponse,
    onto: Option<ChangesetId>,
    reasons: &[(String, String)],
    all: bool,
) -> Vec<String> {
    let (mut out, tail) = status_parts(resp, onto, reasons);
    // Cut, only the rows chosen; else every path, those that need nothing
    // more too, in the server's order.
    let (shown, more) = match waiting_rows(resp, all) {
        (rows, Some(more)) => (rows, Some(more)),
        (_, None) => (resp.paths.iter().collect(), None),
    };
    // Measured as shown, escaped, so the columns line up.
    let width = shown
        .iter()
        .map(|p| one_line(p.path.as_str()).chars().count())
        .max()
        .unwrap_or(0);
    if !landed(resp) {
        for p in shown {
            let (state, why) = path_state(p);
            out.push(one_line(&format!(
                "  {state:<8} {:<width$}  {why}",
                one_line(p.path.as_str())
            )));
        }
        out.extend(more);
        if resp.paths.is_empty() {
            out.push("  (no changed paths)".into());
        }
    }
    out.extend(tail);
    out
}

/// What `review status` says above the paths' lines (the verdict, and that
/// reviews decide nothing more or that none is needed) and below them
/// (reasons, origins, a refusal, the diff), so `review show` can put its
/// own path lines between.
pub fn status_parts(
    resp: &ReviewStatusResponse,
    onto: Option<ChangesetId>,
    reasons: &[(String, String)],
) -> (Vec<String>, Vec<String>) {
    let mut top = vec![format!(
        "changeset {} on {}: {}",
        short(resp.changeset),
        resp.target_ref,
        if landed(resp) {
            // Its land is past: "not approved" would read as a problem.
            format!("landed on {}", resp.target_ref)
        } else if resp.approved {
            "approved".into()
        } else {
            "not approved".into()
        }
    )];
    if landed(resp) {
        // What each path would need no longer decides anything there; a
        // PENDING line would read as work left to do.
        top.push(format!(
            "  reviews decide nothing more on {}: it holds the changeset",
            one_line(&resp.target_ref)
        ));
    } else {
        top.extend(no_review_required(resp).map(|l| format!("  {l}")));
    }
    let mut tail = reason_lines(resp, reasons);
    for o in &resp.origins {
        tail.push(origin_line(resp.changeset, o));
        tail.extend(rebase_note(resp, o, onto));
    }
    if let Some(why) = &resp.refused {
        tail.push(format!("refused: {why}"));
    }
    tail.push(format!("diff: leep diff {}", short(resp.changeset)));
    (plain(top), plain(tail))
}

/// What became of the verdicts on an origin the changeset names
/// (`leep.rebased_from`): carried, or why not and how to compare.
fn origin_line(id: ChangesetId, o: &OriginStatus) -> String {
    let mut by: Vec<String> = Vec::new();
    for v in [Verdict::Approve, Verdict::Reject, Verdict::Withdrawn] {
        let names: Vec<&str> = o
            .reviews
            .iter()
            .filter(|r| r.verdict == v)
            .map(|r| r.reviewer.as_str())
            .collect();
        if !names.is_empty() {
            let word = match v {
                Verdict::Approve => "approved",
                Verdict::Reject => "rejected",
                Verdict::Withdrawn => "withdrawn",
            };
            by.push(format!("{word} by {}", names.join(", ")));
        }
    }
    let mut line = format!("replaces {}", short(o.from));
    if !by.is_empty() {
        line.push_str(&format!(", {}", by.join(", ")));
    }
    if o.carried {
        line.push_str("; carried");
        // When nothing carries, the reason already names them.
        for n in &o.not_counted {
            line.push_str(&format!(
                "; approval by {} does not count here: {}",
                n.reviewer, n.reason
            ));
        }
        return line;
    }
    // A reason beside `differs` says why the path does not carry (an
    // identical-only path, ADR 0092), so it is the better word.
    let why = match (&o.reason, o.differs.is_empty()) {
        (Some(reason), _) => reason.clone(),
        (None, false) => {
            let paths: Vec<&str> = o.differs.iter().map(|p| p.as_str()).collect();
            format!("{} differs", paths.join(", "))
        }
        (None, true) => "nothing it reviewed is reproduced".into(),
    };
    line.push_str(&format!(
        "; not carried: {why} (leep diff {}; leep diff {})",
        short(o.from),
        short(id)
    ));
    line
}

/// Most paths a rebase note names before `(+N)`.
const NOTE_PATHS: usize = 5;

/// What a rebase that carried verdicts did to the change: nothing a
/// reviewer has to look at again, by rule (ADR 0089), so an author does
/// not diff the two ids by hand.
fn rebase_note(
    resp: &ReviewStatusResponse,
    o: &OriginStatus,
    onto: Option<ChangesetId>,
) -> Option<String> {
    if !o.carried {
        return None;
    }
    let carried: Vec<String> = resp
        .paths
        .iter()
        .filter(|p| p.carried_from == Some(o.from))
        .map(|p| match p.carried_rule.as_deref() {
            Some(rule) => format!("{} {rule}", p.path),
            None => p.path.to_string(),
        })
        .collect();
    if carried.is_empty() {
        return None;
    }
    let mut named = carried[..carried.len().min(NOTE_PATHS)].join(", ");
    if carried.len() > NOTE_PATHS {
        named.push_str(&format!(" (+{})", carried.len() - NOTE_PATHS));
    }
    Some(format!(
        "  rebased from {}{}: your changes are unchanged ({named})",
        short(o.from),
        onto.map(|b| format!(" onto {}", short(b)))
            .unwrap_or_default(),
    ))
}

/// How a carried verdict's path reproduces the reviewed change, in words.
fn carried_note(p: &PathReview) -> Option<String> {
    let from = p.carried_from?;
    let how = match p.carried_rule.as_deref() {
        Some("identical") => " (identical)",
        Some("rebased") => " (rebased onto the new base)",
        Some("union") => " (both sides' insertions kept)",
        _ => "",
    };
    Some(format!("; carried from {}{how}", short(from)))
}

/// ` (from src/OWNERS, OWNERS)`: the files that name a path's owners, from
/// servers that say.
fn owners_from(p: &PathReview) -> String {
    if p.owners_files.is_empty() {
        String::new()
    } else {
        format!(" (from {})", p.owners_files.join(", "))
    }
}

/// The state column and the explanation for one path, saying where a
/// carried verdict came from.
pub(crate) fn path_state(p: &PathReview) -> (&'static str, String) {
    let (state, mut why) = path_rule_state(p);
    if matches!(p.rule.as_str(), "owner" | "rejected") {
        if let Some(note) = carried_note(p) {
            why.push_str(&note);
        }
    }
    if p.approvable == Some(false) {
        why.push_str("; none of its owners can approve it now");
    }
    (state, why)
}

fn path_rule_state(p: &PathReview) -> (&'static str, String) {
    let who = |names: &[String]| names.join(", ");
    let whose = if p.owners.is_empty() {
        "any reviewer"
    } else {
        "owner"
    };
    let rejected = || {
        // A review that cannot be read counts as a rejection, as the land's
        // refusal words it.
        let (lost, given): (Vec<String>, Vec<String>) = p
            .rejected_by
            .iter()
            .cloned()
            .partition(|n| p.unreadable_by.contains(n));
        let mut parts = Vec::new();
        if !given.is_empty() {
            parts.push(format!("rejected by {}", who(&given)));
        }
        match lost.as_slice() {
            [] => {}
            [one] => parts.push(format!(
                "has a review by {one} that cannot be read; {one} must give it again"
            )),
            many => parts.push(format!(
                "has reviews by {} that cannot be read; each must give theirs again",
                who(many)
            )),
        }
        let mut why = parts.join("; ");
        if !p.approved_by.is_empty() {
            why.push_str(&format!("; approved by {}", who(&p.approved_by)));
        }
        why
    };
    match p.rule.as_str() {
        "pending" if p.owners.is_empty() => {
            ("PENDING", "needs an approval from any reviewer".into())
        }
        "pending" => (
            "PENDING",
            format!("needs one of: {}{}", who(&p.owners), owners_from(p)),
        ),
        "rejected" => ("REJECTED", rejected()),
        "owner" => (
            "ok",
            format!("approved by {} ({whose})", who(&p.approved_by)),
        ),
        "merge_parent" => ("ok", "unchanged from a merge parent".into()),
        rule if rule.starts_with("auto:") => ("ok", format!("needs no review ({rule})")),
        // A rule this client does not know: say it as the server does.
        rule => ("?", format!("rule {rule}")),
    }
}

/// Each current rejection's reviewer and comment, a reviewer's own verdict
/// before one carried from another changeset. A rejection without a
/// comment is left out: there is no reason to show.
pub fn reject_reasons(resp: &ReviewsResponse) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut entries: Vec<_> = resp.reviews.iter().collect();
    entries.sort_by_key(|e| e.carried_from.is_some());
    for e in entries {
        if e.verdict == Verdict::Reject
            && !e.comment.trim().is_empty()
            && !out.iter().any(|(who, _)| *who == e.reviewer)
        {
            out.push((e.reviewer.clone(), e.comment.clone()));
        }
    }
    out
}

/// `rejected by dan: "too slow"` for each reviewer a REJECTED path names
/// who gave a reason, in the order the paths name them.
pub fn reason_lines(resp: &ReviewStatusResponse, reasons: &[(String, String)]) -> Vec<String> {
    let mut named: Vec<&str> = Vec::new();
    for p in resp.paths.iter().filter(|p| p.rule == "rejected") {
        for who in &p.rejected_by {
            if !named.contains(&who.as_str()) {
                named.push(who);
            }
        }
    }
    named
        .into_iter()
        .filter_map(|who| {
            reasons
                .iter()
                .find(|(r, _)| r == who)
                .map(|(_, why)| format!("  rejected by {who}: {why:?}"))
        })
        .collect()
}

/// The reasons behind a status that rejects something; best effort, as
/// the status is what was asked for.
pub fn reasons_if_rejected(r: &Remote, resp: &ReviewStatusResponse) -> Vec<(String, String)> {
    if !rejected(resp) {
        return Vec::new();
    }
    r.client
        .reviews(&resp.changeset)
        .map(|x| reject_reasons(&x))
        .unwrap_or_default()
}

/// After a verdict: whether the changeset may now land on `target_ref`, or
/// which paths still hold it back.
pub fn verdict_follow_up(resp: &ReviewStatusResponse) -> Vec<String> {
    if resp.approved {
        return vec![format!("now approved for {}", resp.target_ref)];
    }
    let mut out = vec![format!("not yet approved for {}:", resp.target_ref)];
    let (shown, more) = waiting_rows(resp, false);
    for p in shown {
        let (state, why) = path_state(p);
        out.push(format!("  {state:<8} {}  {why}", one_line(p.path.as_str())));
    }
    out.extend(more);
    plain(out)
}

/// Human-readable review list.
pub fn review_lines(id: leep_core::ChangesetId, resp: &ReviewsResponse) -> Vec<String> {
    if resp.reviews.is_empty() {
        return vec![format!("changeset {} has no reviews", short(id))];
    }
    let mut out = vec![format!(
        "{} on {}:",
        plural(resp.reviews.len(), "review"),
        short(id)
    )];
    // A carried review counts for landing; the note would then be false.
    let carried = resp.reviews.iter().any(|r| r.carried_from.is_some());
    if let Some(via) = resp.via.filter(|_| !carried) {
        out.push(format!(
            "  (reviews of {}, which this changeset was rebased from; they do not count for landing)",
            short(via)
        ));
    }
    for r in &resp.reviews {
        let mut line = format!(
            "  {} {} {}",
            r.reviewer,
            r.verdict.as_str(),
            utc_time(r.timestamp)
        );
        if !r.comment.is_empty() {
            line.push_str(&format!(" {:?}", r.comment));
        }
        match (&r.source, &r.via) {
            (Some(s), Some(v)) => line.push_str(&format!(" [{s} via {v}]")),
            (Some(s), None) => line.push_str(&format!(" [{s}]")),
            (None, Some(v)) => line.push_str(&format!(" [via {v}]")),
            (None, None) => {}
        }
        if let Some(from) = r.carried_from {
            line.push_str(&format!(" (carried from {})", short(from)));
        }
        out.push(line);
    }
    plain(out)
}

#[cfg(test)]
mod tests {
    use leep_core::api::ReviewEntry;
    use leep_core::review::Review;
    use leep_core::{ChangesetId, Hash, RepoPath};

    use super::*;

    fn id() -> ChangesetId {
        ChangesetId(Hash::of_blob(b"x"))
    }

    /// Only an approval stored for the changeset itself counts as the one
    /// whose answer was lost.
    #[test]
    fn only_an_own_approval_counts_after_a_lost_answer() {
        let entry = |who: &str, verdict, carried: bool| ReviewEntry {
            review: Review {
                reviewer: who.into(),
                verdict,
                comment: String::new(),
                timestamp: 0,
            },
            source: None,
            via: None,
            carried_from: carried.then(id),
        };
        let resp = |reviews, via: bool| ReviewsResponse {
            reviews,
            via: via.then(id),
        };
        assert!(approves(
            &resp(vec![entry("me", Verdict::Approve, false)], false),
            "me"
        ));
        assert!(!approves(
            &resp(vec![entry("me", Verdict::Approve, true)], false),
            "me"
        ));
        assert!(!approves(
            &resp(vec![entry("me", Verdict::Approve, false)], true),
            "me"
        ));
        assert!(!approves(
            &resp(vec![entry("you", Verdict::Approve, false)], false),
            "me"
        ));
        assert!(!approves(
            &resp(vec![entry("me", Verdict::Reject, false)], false),
            "me"
        ));
    }

    fn path(p: &str, rule: &str, owners: &[&str], ok: &[&str], no: &[&str]) -> PathReview {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect();
        PathReview {
            approvable: None,
            unreadable_by: Vec::new(),
            path: RepoPath::new(p).unwrap(),
            rule: rule.into(),
            owners: v(owners),
            approved_by: v(ok),
            rejected_by: v(no),
            carried_from: None,
            carried_rule: None,
            carry: None,
            owners_files: vec![],
            carry_source: None,
        }
    }

    fn resp(paths: Vec<PathReview>, required: Option<bool>) -> ReviewStatusResponse {
        ReviewStatusResponse {
            changeset: id(),
            target_ref: "main".into(),
            approved: false,
            paths,
            on_refs: vec![],
            origins: vec![],
            refused: None,
            review_required: required,
        }
    }

    /// A first land's many paths: ten waiting ones listed, the rest
    /// counted with the command that lists them; `--all` lists them all.
    #[test]
    fn many_waiting_paths_list_ten_and_count_the_rest() {
        let mut paths: Vec<PathReview> = (0..116)
            .map(|i| path(&format!("src/f{i:03}.rs"), "pending", &[], &[], &[]))
            .collect();
        paths.push(path("README.md", "merge_parent", &[], &[], &[]));
        let r = resp(paths, Some(true));
        let lines = status_lines_with(&r, None, &[], false);
        let rows: Vec<_> = lines.iter().filter(|l| l.contains("PENDING")).collect();
        assert_eq!(rows.len(), 10, "{lines:?}");
        assert!(
            rows[0].contains("src/f000.rs") && rows[9].contains("src/f009.rs"),
            "{rows:?}"
        );
        let more = format!(
            "  ... and 106 more paths need review, and 1 more needs nothing more \
             (`leep review status {} --ref main --all` lists every path)",
            short(id())
        );
        assert!(lines.contains(&more), "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("README.md")), "{lines:?}");
        let all = status_lines_with(&r, None, &[], true);
        assert_eq!(all.iter().filter(|l| l.contains("PENDING")).count(), 116);
        assert!(all.iter().any(|l| l.contains("README.md")), "{all:?}");
        assert!(
            !all.iter().any(|l| l.contains("more paths need")),
            "{all:?}"
        );
        let follow = verdict_follow_up(&r);
        assert_eq!(follow.iter().filter(|l| l.contains("PENDING")).count(), 10);
        assert!(
            follow
                .iter()
                .any(|l| l.contains("106 more paths need review")),
            "{follow:?}"
        );
    }

    /// A rejected path and one no owner can approve, past the tenth, come
    /// first in review status and a verdict's follow-up; the count says
    /// what kind each path left out is.
    #[test]
    fn rejected_and_unapprovable_paths_come_first() {
        let mut paths: Vec<PathReview> = (0..116)
            .map(|i| path(&format!("src/f{i:03}.rs"), "pending", &[], &[], &[]))
            .collect();
        paths[49] = path("src/f049.rs", "rejected", &[], &[], &["dan"]);
        paths[79].approvable = Some(false);
        let r = resp(paths, Some(true));
        let rows = |lines: &[String]| -> Vec<String> {
            lines
                .iter()
                .filter(|l| l.starts_with("  PENDING") || l.starts_with("  REJECTED"))
                .cloned()
                .collect()
        };
        for lines in [
            status_lines_with(&r, None, &[], false),
            verdict_follow_up(&r),
        ] {
            let rows = rows(&lines);
            assert_eq!(rows.len(), 10, "{lines:?}");
            assert!(
                rows[0].contains("REJECTED") && rows[0].contains("src/f049.rs"),
                "{rows:?}"
            );
            assert!(rows[1].contains("src/f079.rs"), "{rows:?}");
            assert!(rows[2].contains("src/f000.rs") && rows[9].contains("src/f007.rs"));
            assert!(
                lines
                    .iter()
                    .any(|l| l.starts_with("  ... and 106 more paths need review (")),
                "{lines:?}"
            );
        }
        // With --all, the server's order.
        let all = rows(&status_lines_with(&r, None, &[], true));
        assert!(all[49].contains("src/f049.rs"), "{all:?}");

        // Twelve rejected: ten listed, the two left out counted as rejected.
        let mut paths: Vec<PathReview> = (0..30)
            .map(|i| path(&format!("f{i:02}"), "pending", &[], &[], &[]))
            .collect();
        for p in paths.iter_mut().skip(5).take(12) {
            p.rule = "rejected".into();
            p.rejected_by = vec!["dan".into()];
        }
        paths[25].approvable = Some(false);
        paths.push(path("README.md", "merge_parent", &[], &[], &[]));
        paths.push(path("LICENSE", "merge_parent", &[], &[], &[]));
        let r = resp(paths, Some(true));
        let lines = status_lines_with(&r, None, &[], false);
        let shown = rows(&lines);
        assert!(shown.iter().all(|l| l.contains("REJECTED")), "{shown:?}");
        let more = format!(
            "  ... and 20 more paths wait, 2 of them rejected and 1 that none of its owners \
             can approve now, and 2 more need nothing more (`leep review status {} --ref main \
             --all` lists every path)",
            short(id())
        );
        assert!(lines.contains(&more), "{lines:?}");
    }

    /// The count's singular forms.
    #[test]
    fn the_count_says_one_in_the_singular() {
        let make = |last: PathReview, settled: usize| {
            let mut paths: Vec<PathReview> = (0..10)
                .map(|i| path(&format!("f{i:02}"), "pending", &[], &[], &[]))
                .collect();
            paths.push(last);
            for i in 0..settled {
                paths.push(path(&format!("s{i}"), "merge_parent", &[], &[], &[]));
            }
            // The one left out is the last waiting one: put the ten
            // listed first by making them must-see.
            for p in paths.iter_mut().take(10) {
                p.approvable = Some(false);
            }
            resp(paths, Some(true))
        };
        let line = |r: &ReviewStatusResponse| -> String {
            status_lines_with(r, None, &[], false)
                .into_iter()
                .find(|l| l.starts_with("  ... and"))
                .unwrap()
        };
        let plain = path("z", "pending", &[], &[], &[]);
        assert!(
            line(&make(plain.clone(), 1))
                .starts_with("  ... and 1 more path needs review, and 1 more needs nothing more ("),
            "{}",
            line(&make(plain, 1))
        );
        let rejected = path("z", "rejected", &[], &[], &["dan"]);
        // Ten must-see rows are listed; the rejected one past them is
        // still counted as rejected.
        let r = make(rejected, 0);
        assert!(
            line(&r).starts_with("  ... and 1 more path waits: rejected ("),
            "{}",
            line(&r)
        );
        let mut stuck = path("z", "pending", &[], &[], &[]);
        stuck.approvable = Some(false);
        assert!(
            line(&make(stuck, 2)).starts_with(
                "  ... and 1 more path waits: none of its owners can approve it now, and 2 \
                 more need nothing more ("
            ),
            "{}",
            line(&make(path("z", "pending", &[], &[], &[]), 2))
        );
    }

    /// Ten waiting paths are all listed, with nothing counted; eleven
    /// count the one left over in the singular.
    #[test]
    fn ten_waiting_paths_are_all_listed() {
        let many = |n: usize| {
            resp(
                (0..n)
                    .map(|i| path(&format!("f{i:02}"), "pending", &[], &[], &[]))
                    .collect(),
                Some(true),
            )
        };
        let ten = status_lines_with(&many(10), None, &[], false);
        assert_eq!(ten.iter().filter(|l| l.contains("PENDING")).count(), 10);
        assert!(!ten.iter().any(|l| l.contains("... and")), "{ten:?}");
        let eleven = status_lines_with(&many(11), None, &[], false);
        assert!(
            eleven
                .iter()
                .any(|l| l.starts_with("  ... and 1 more path needs review (")),
            "{eleven:?}"
        );
    }

    #[test]
    fn a_ref_that_requires_no_review_keeps_the_verdict() {
        // The policy is a note beside the verdict, which is still the
        // reviewers' answer: not approved, PENDING, exit 1.
        let r = resp(vec![path("a", "pending", &["bob"], &[], &[])], Some(false));
        let lines = status_lines(&r);
        assert!(lines[0].ends_with(": not approved"), "{lines:?}");
        assert_eq!(
            lines[1],
            "  main requires no review: a land there does not wait for one"
        );
        assert!(lines[2].starts_with("  PENDING  a"), "{lines:?}");
        assert_eq!(status_exit(&r), exit::USER);
        let mut ok = r.clone();
        ok.approved = true;
        assert!(status_lines(&ok)[0].ends_with(": approved"));
        assert_eq!(status_exit(&ok), exit::OK);
        // Where the policy requires review, or an older server does not
        // say, there is no note.
        for required in [Some(true), None] {
            let other = resp(vec![path("a", "pending", &["bob"], &[], &[])], required);
            assert_eq!(
                status_lines(&other),
                lines[..1]
                    .iter()
                    .chain(&lines[2..])
                    .cloned()
                    .collect::<Vec<_>>()
            );
            assert_eq!(no_review_required(&other), None);
            assert_eq!(status_exit(&other), exit::USER);
        }
        // Once the ref holds the changeset, the landed line says it all.
        let mut held = r.clone();
        held.on_refs = vec!["main".into()];
        assert_eq!(no_review_required(&held), None);
    }

    #[test]
    fn an_unreadable_review_is_named_as_the_land_names_it() {
        let mut p = path(
            "a",
            "rejected",
            &["bob", "mallory"],
            &[],
            &["bob", "mallory"],
        );
        p.unreadable_by = vec!["mallory".into()];
        let (state, why) = path_state(&p);
        assert_eq!(state, "REJECTED");
        assert_eq!(
            why,
            "rejected by bob; has a review by mallory that cannot be read; mallory must give \
             it again"
        );
    }

    #[test]
    fn a_path_nobody_can_approve_says_so_and_stops_a_wait() {
        let mut p = path("a", "pending", &["ghost"], &[], &[]);
        p.approvable = Some(false);
        let (_, why) = path_state(&p);
        assert!(
            why.ends_with("; none of its owners can approve it now"),
            "{why}"
        );
        let r = resp(vec![p], Some(true));
        assert!(unapprovable(&r).is_some());
        let mut ok = path("b", "pending", &["bob"], &[], &[]);
        ok.approvable = Some(true);
        assert!(unapprovable(&resp(vec![ok], Some(true))).is_none());
    }

    #[test]
    fn approving_below_says_what_was_approved_kept_and_refused() {
        let (a, b, c) = (
            ChangesetId(Hash::of_blob(b"a")),
            ChangesetId(Hash::of_blob(b"b")),
            ChangesetId(Hash::of_blob(b"c")),
        );
        let below = Below {
            approved: vec![a, b],
            already: vec![c],
            failed: vec![(c, "no".into())],
            skipped: None,
        };
        let lines = below_lines(&below, "main");
        assert_eq!(
            lines[0],
            format!(
                "Also approved 2 changesets below it that a land onto main adds: {}, {}",
                short(a),
                short(b)
            )
        );
        assert_eq!(
            lines[1],
            format!("(1 changeset below it already approved: {})", short(c))
        );
        assert!(lines[2].contains("the land still waits on it"), "{lines:?}");
        assert!(below_lines(&Below::default(), "main").is_empty());
        let skipped = Below {
            skipped: Some("why".into()),
            ..Below::default()
        };
        assert_eq!(below_lines(&skipped, "main"), ["(why)"]);
    }

    #[test]
    fn status_says_what_each_path_needs() {
        let resp = ReviewStatusResponse {
            review_required: None,
            changeset: id(),
            target_ref: "main".into(),
            approved: false,
            paths: vec![
                path("a.rs", "auto:comment_only", &["alice"], &[], &[]),
                path("b.rs", "pending", &["alice", "bob"], &[], &[]),
                path("c.rs", "rejected", &[], &["carol"], &["dan"]),
                path("d.rs", "owner", &[], &["rhea"], &[]),
                path("e.rs", "owner", &["alice"], &["alice"], &[]),
                path("f.rs", "pending", &[], &[], &[]),
                path("g.rs", "merge_parent", &[], &[], &[]),
                path("h.rs", "future_rule", &[], &[], &[]),
            ],
            on_refs: Default::default(),
            refused: None,
            origins: Default::default(),
        };
        let lines = status_lines(&resp);
        let short = short(id());
        assert_eq!(
            lines,
            [
                format!("changeset {short} on main: not approved"),
                "  ok       a.rs  needs no review (auto:comment_only)".into(),
                "  PENDING  b.rs  needs one of: alice, bob".into(),
                "  REJECTED c.rs  rejected by dan; approved by carol".into(),
                "  ok       d.rs  approved by rhea (any reviewer)".into(),
                "  ok       e.rs  approved by alice (owner)".into(),
                "  PENDING  f.rs  needs an approval from any reviewer".into(),
                "  ok       g.rs  unchanged from a merge parent".into(),
                "  ?        h.rs  rule future_rule".into(),
                format!("diff: leep diff {short}"),
            ]
        );
        for l in &lines {
            assert!(
                !l.contains("PENDING  pending") && !l.contains(" owner "),
                "{l}"
            );
        }
        let follow = verdict_follow_up(&resp);
        assert_eq!(follow[0], "not yet approved for main:");
        assert_eq!(follow.len(), 5, "{follow:?}");
        assert!(
            follow[1].contains("b.rs") && follow[3].contains("f.rs"),
            "{follow:?}"
        );
    }

    #[test]
    fn empty_status_says_so() {
        let resp = ReviewStatusResponse {
            review_required: None,
            changeset: id(),
            target_ref: "main".into(),
            approved: true,
            paths: vec![],
            on_refs: Default::default(),
            refused: None,
            origins: Default::default(),
        };
        let lines = status_lines(&resp);
        assert!(lines[0].ends_with(": approved"));
        assert_eq!(lines[1], "  (no changed paths)");
        assert_eq!(verdict_follow_up(&resp), ["now approved for main"]);
    }

    #[test]
    fn review_list_mentions_via() {
        let none = ReviewsResponse {
            reviews: vec![],
            via: None,
        };
        assert!(review_lines(id(), &none)[0].contains("no reviews"));
        let resp = ReviewsResponse {
            reviews: vec![ReviewEntry {
                source: Some("github:o/r#1".into()),
                via: Some("mirror".into()),
                review: Review {
                    reviewer: "alice".into(),
                    verdict: Verdict::Approve,
                    comment: "ok".into(),
                    timestamp: 0,
                },
                carried_from: Default::default(),
            }],
            via: Some(ChangesetId(Hash::of_blob(b"orig"))),
        };
        let lines = review_lines(id(), &resp);
        assert!(lines[0].starts_with("1 review "), "{lines:?}");
        assert!(lines[1].contains("rebased from"));
        assert!(lines[2].contains("alice approve 1970-01-01") && lines[2].contains("\"ok\""));
        assert!(lines[2].ends_with("[github:o/r#1 via mirror]"), "{lines:?}");
    }

    #[test]
    fn a_landed_changeset_says_so_instead_of_not_approved() {
        let mut resp = ReviewStatusResponse {
            review_required: None,
            changeset: id(),
            target_ref: "main".into(),
            approved: false,
            paths: vec![path("a.rs", "pending", &[], &[], &[])],
            on_refs: vec!["release".into()],
            refused: None,
            origins: vec![],
        };
        // Held by another ref only: still judged for main.
        assert!(status_lines(&resp)[0].ends_with(": not approved"));
        resp.refused = Some("changeset x has an OWNERS line that is no directive".into());
        let lines = status_lines(&resp);
        assert_eq!(
            lines[lines.len() - 2],
            "refused: changeset x has an OWNERS line that is no directive"
        );
        resp.refused = None;
        assert_eq!(status_exit(&resp), exit::USER);
        resp.on_refs.push("main".into());
        let lines = status_lines(&resp);
        assert!(lines[0].ends_with(": landed on main"));
        // No PENDING line for a ref that already holds it.
        assert_eq!(
            lines[1],
            "  reviews decide nothing more on main: it holds the changeset"
        );
        assert!(!lines.iter().any(|l| l.contains("PENDING")), "{lines:?}");
        assert_eq!(status_exit(&resp), exit::OK);
        assert_eq!(other_ref_note(&resp), None);
    }

    #[test]
    fn a_status_for_another_ref_names_the_default_one() {
        let mut resp = ReviewStatusResponse {
            review_required: None,
            changeset: id(),
            target_ref: "review/x".into(),
            approved: false,
            paths: vec![path("a.rs", "pending", &[], &[], &[])],
            on_refs: vec![],
            refused: None,
            origins: vec![],
        };
        let want = format!(
            "note: judged for review/x, this working copy's target; for main: \
             `leep review status {} --ref main`",
            short(id())
        );
        assert_eq!(other_ref_note(&resp).as_deref(), Some(want.as_str()));
        resp.on_refs = vec!["review/x".into()];
        assert_eq!(other_ref_note(&resp).as_deref(), Some(want.as_str()));
        resp.on_refs.clear();
        resp.approved = true;
        assert_eq!(other_ref_note(&resp), None);
        resp.target_ref = "main".into();
        resp.approved = false;
        assert_eq!(other_ref_note(&resp), None);
    }

    #[test]
    fn verdict_notes_name_the_refs_and_what_was_taken_back() {
        let x = ChangesetId(Hash::of_blob(b"orig"));
        let mut resp = AddReviewResponse {
            reviewer: "rhea".into(),
            verdict: Verdict::Withdrawn,
            on_refs: vec![],
            taken_back: vec![],
        };
        assert!(verdict_notes(Verdict::Withdrawn, &resp).is_empty());
        resp.on_refs = vec!["main".into(), "release".into()];
        resp.taken_back = vec![x];
        assert_eq!(
            verdict_notes(Verdict::Withdrawn, &resp),
            [
                "already on main, release: verdicts now only affect copies (cherry-picks, rebases)"
                    .to_string(),
                format!(
                    "also withdrawn on {} (your approval of it carried here)",
                    short(x)
                ),
            ]
        );
        assert!(verdict_notes(Verdict::Reject, &resp)[1].starts_with("also rejected on "));
    }

    #[test]
    fn carried_reviews_say_where_from_and_count() {
        let from = ChangesetId(Hash::of_blob(b"orig"));
        let resp = ReviewsResponse {
            reviews: vec![ReviewEntry {
                source: None,
                via: None,
                review: Review {
                    reviewer: "rhea".into(),
                    verdict: Verdict::Approve,
                    comment: String::new(),
                    timestamp: 0,
                },
                carried_from: Some(from),
            }],
            // Even beside a `via` (from an older server mixing both), the
            // "do not count" note would be false.
            via: Some(from),
        };
        let lines = review_lines(id(), &resp);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[1].ends_with(&format!("(carried from {})", short(from))),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("do not count")),
            "{lines:?}"
        );
    }

    /// Set-aside approvals are named after a carried origin; without any the
    /// line is what it was before servers sent them.
    #[test]
    fn an_origin_line_names_approvals_set_aside() {
        use leep_core::api::{NotCounted, OriginReview};
        let x = ChangesetId(Hash::of_blob(b"orig"));
        let sx = short(x);
        let mut o = OriginStatus {
            from: x,
            reviews: vec![OriginReview {
                reviewer: "rhea".into(),
                verdict: Verdict::Approve,
            }],
            carried: true,
            differs: vec![],
            reason: None,
            not_counted: vec![],
        };
        assert_eq!(
            origin_line(id(), &o),
            format!("replaces {sx}, approved by rhea; carried")
        );
        o.not_counted = vec![NotCounted {
            reviewer: "orch".into(),
            reason: "orch made it".into(),
        }];
        assert_eq!(
            origin_line(id(), &o),
            format!(
                "replaces {sx}, approved by rhea; carried; approval by orch does not count \
                 here: orch made it"
            )
        );
        // Not carried: the reason already names them, once.
        o.carried = false;
        o.reason = Some("approval by orch does not count here: orch made it".into());
        let line = origin_line(id(), &o);
        assert_eq!(line.matches("does not count").count(), 1, "{line}");
    }

    #[test]
    fn status_says_how_a_verdict_carried_and_why_one_did_not() {
        use leep_core::api::OriginReview;
        let x = ChangesetId(Hash::of_blob(b"orig"));
        let x2 = ChangesetId(Hash::of_blob(b"orig2"));
        let mut a = path("a.rs", "owner", &["rhea"], &["rhea"], &[]);
        a.carried_from = Some(x);
        a.carried_rule = Some("rebased".into());
        let origin = |from, carried, differs: &[&str], reason: Option<&str>| OriginStatus {
            from,
            reviews: vec![
                OriginReview {
                    reviewer: "rhea".into(),
                    verdict: Verdict::Approve,
                },
                OriginReview {
                    reviewer: "bo".into(),
                    verdict: Verdict::Reject,
                },
            ],
            carried,
            differs: differs.iter().map(|p| RepoPath::new(*p).unwrap()).collect(),
            reason: reason.map(String::from),
            not_counted: Vec::new(),
        };
        let resp = ReviewStatusResponse {
            review_required: None,
            changeset: id(),
            target_ref: "main".into(),
            approved: false,
            paths: vec![a, path("b.rs", "pending", &["rhea"], &[], &[])],
            on_refs: vec![],
            refused: None,
            origins: vec![
                origin(x, true, &[], None),
                origin(x2, false, &["b.rs"], None),
                origin(x2, false, &[], Some("it is a merge")),
                origin(
                    x2,
                    false,
                    &["b.rs"],
                    Some("b.rs is identical-only (src/OWNERS)"),
                ),
            ],
        };
        let (y, sx, sx2) = (short(id()), short(x), short(x2));
        assert_eq!(
            status_lines(&resp)[1..],
            [
                format!(
                    "  ok       a.rs  approved by rhea (owner); carried from {sx} (rebased onto the new base)"
                ),
                "  PENDING  b.rs  needs one of: rhea".to_string(),
                format!("replaces {sx}, approved by rhea, rejected by bo; carried"),
                format!("  rebased from {sx}: your changes are unchanged (a.rs rebased)"),
                format!(
                    "replaces {sx2}, approved by rhea, rejected by bo; not carried: b.rs differs \
                     (leep diff {sx2}; leep diff {y})"
                ),
                format!(
                    "replaces {sx2}, approved by rhea, rejected by bo; not carried: it is a merge \
                     (leep diff {sx2}; leep diff {y})"
                ),
                format!(
                    "replaces {sx2}, approved by rhea, rejected by bo; not carried: b.rs is \
                     identical-only (src/OWNERS) (leep diff {sx2}; leep diff {y})"
                ),
                format!("diff: leep diff {y}"),
            ]
        );
        assert_eq!(
            status_lines_onto(&resp, Some(x2))[4],
            format!("  rebased from {sx} onto {sx2}: your changes are unchanged (a.rs rebased)")
        );
    }

    #[test]
    fn rejections_say_why_once_per_reviewer() {
        let entry = |who: &str, v, comment: &str, carried: bool| ReviewEntry {
            source: None,
            via: None,
            review: Review {
                reviewer: who.into(),
                verdict: v,
                comment: comment.into(),
                timestamp: 0,
            },
            carried_from: carried.then(id),
        };
        let resp = ReviewsResponse {
            reviews: vec![
                entry("bo", Verdict::Reject, "old reason", true),
                entry("al", Verdict::Approve, "fine", false),
                entry("bo", Verdict::Reject, "needs a test", false),
                entry("cy", Verdict::Reject, "  ", false),
                entry("dee", Verdict::Reject, "slow", true),
            ],
            via: None,
        };
        let reasons = reject_reasons(&resp);
        assert_eq!(
            reasons,
            [
                ("bo".to_string(), "needs a test".to_string()),
                ("dee".to_string(), "slow".to_string()),
            ]
        );
        let st = ReviewStatusResponse {
            review_required: None,
            changeset: id(),
            target_ref: "main".into(),
            approved: false,
            paths: vec![
                path("a.rs", "rejected", &[], &[], &["dee", "bo"]),
                path("b.rs", "rejected", &[], &[], &["bo", "cy"]),
                path("c.rs", "owner", &[], &["al"], &[]),
            ],
            on_refs: vec![],
            refused: None,
            origins: vec![],
        };
        assert_eq!(
            reason_lines(&st, &reasons),
            [
                "  rejected by dee: \"slow\"",
                "  rejected by bo: \"needs a test\"",
            ]
        );
        let lines = status_lines_with(&st, None, &reasons, false);
        assert_eq!(lines[4], "  rejected by dee: \"slow\"", "{lines:?}");
        // Without reasons the status reads as before.
        assert_eq!(status_lines(&st).len(), lines.len() - 2);
    }

    #[test]
    fn waiting_backs_off_to_a_minute_and_zero_means_no_limit() {
        let b = Backoff::waiting(0);
        assert_eq!(b.limit, None);
        assert_eq!(
            (b.first, b.max),
            (Duration::from_secs(2), Duration::from_secs(60))
        );
        assert_eq!(Backoff::waiting(90).limit, Some(Duration::from_secs(90)));
    }
}

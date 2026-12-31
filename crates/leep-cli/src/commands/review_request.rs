//! `leep review request`, `leep review inbox` and `leep review cancel`:
//! ask for a review through the server and see what waits for you
//! (ADR 0086).

use std::time::{Duration, Instant};

use clap::Args;
use leep_core::api::{
    CloseReason, CreateReviewRequest, ReviewOutcome, ReviewRequestEntry, ReviewRequestState,
    ReviewRequestsResponse,
};
use leep_core::outln;
use leep_core::review::Verdict;

use super::review::Backoff;
use super::review_range::{self as range, Range};
use super::{print_json, Remote};
use crate::error::{exit, CliError, ErrorKind, Result};
use crate::fmt::{block, one_line, plural, prose_line, short, utc_time};

#[derive(Args, Debug)]
pub struct RequestArgs {
    /// Changeset to review: id, ref name, or `@` for the working copy base.
    pub rev: String,
    /// Reviewer to ask, by token name; repeat for more. Default: the owners
    /// of the paths still waiting for approval, else anyone who may review.
    #[arg(long = "to", value_name = "NAME")]
    pub to: Vec<String>,
    /// A note for the reviewers; repeat for more paragraphs.
    #[arg(short = 'm', long, value_name = "MESSAGE")]
    pub message: Vec<String>,
    /// Ref the changeset is meant to land on (default: the target ref).
    #[arg(long = "ref")]
    pub target_ref: Option<String>,
    /// Then wait for the verdict, as `leep review status --wait[=SECS]`.
    #[arg(
        long,
        value_name = "SECS",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "3600",
        value_parser = crate::cli::parse_secs
    )]
    pub wait: Option<u64>,
}

#[derive(Args, Debug)]
pub struct InboxArgs {
    /// Requests you made, instead of the ones waiting for you.
    #[arg(long)]
    pub mine: bool,
    /// Every open request, whoever made it and whoever it waits for: what
    /// is waiting for review across the team.
    #[arg(long, conflicts_with_all = ["mine", "by", "wait"])]
    pub open: bool,
    /// The open requests NAME made, and those its agents made (`NAME/w1`,
    /// `NAME/w1/w2`): what a person's agents are waiting on.
    #[arg(long, value_name = "NAME", conflicts_with_all = ["mine", "wait"])]
    pub by: Option<String>,
    /// Include closed requests (landed, withdrawn, superseded or expired)
    /// and, without --mine, the ones already answered.
    #[arg(long)]
    pub all: bool,
    /// Show at most this many (default 50).
    #[arg(short = 'n', long, value_name = "N")]
    pub limit: Option<usize>,
    /// Only requests made within this long (`90m`, `24h`, `7d`; 0: any
    /// age). Default with --mine: 24h, so old asks you forgot do not bury
    /// today's; --all lifts it. Without --mine: any age, since what waits
    /// for you waits however old it is.
    #[arg(long, value_name = "AGE", value_parser = crate::cli::parse_secs)]
    pub since: Option<u64>,
    /// Block until something is listed, up to SECS (default 3600; 0 means
    /// no limit): exit 0 with the list, or 7 (nothing yet) when the time
    /// runs out. The server holds each ask until a request arrives, so this
    /// does not poll. `--wait SECS` works too.
    #[arg(
        long,
        value_name = "SECS",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "3600",
        value_parser = crate::cli::parse_secs
    )]
    pub wait: Option<u64>,
}

#[derive(Args, Debug)]
pub struct CancelArgs {
    /// The request's number, as `leep review inbox --mine` shows it.
    pub id: u64,
}

pub fn request(r: &Remote, args: &RequestArgs) -> Result<i32> {
    let id = r.resolve(&args.rev)?;
    let target = args.target_ref.as_deref().unwrap_or(r.target_ref);
    // What the land would add, best effort: a request is about all of it,
    // since the land policy judges every changeset, not only the tip.
    let landing = range::landing_range(r, id, target).ok();
    let stack = landing.as_ref().filter(|g| g.is_stack());
    let status = stack.map(|g| range::statuses(r, g)).unwrap_or_default();
    // Default reviewers for a stack: the owners of what still waits in any
    // of its changesets. The server, asked with no names, would pick the
    // tip's owners only. It refuses a name that may not review; then it
    // picks as before.
    let mut reviewers = args.to.clone();
    if reviewers.is_empty() && stack.is_some() {
        if let Ok(Some(me)) = r.client.whoami().map(|w| w.name) {
            reviewers = range::pending_owners(&status, &me);
        }
    }
    let ask = |reviewers: Vec<String>| {
        r.client.request_review(&CreateReviewRequest {
            changeset: id,
            target_ref: target.to_string(),
            reviewers,
            message: super::paragraphs(&args.message).unwrap_or_default(),
        })
    };
    let resp = match ask(reviewers.clone()) {
        Err(e) if args.to.is_empty() && !reviewers.is_empty() && e.kind() == ErrorKind::User => {
            ask(Vec::new())
        }
        other => other,
    }
    .map_err(unsupported)
    .map_err(|e| already_on_target(e, &args.rev, target, args.target_ref.is_none()))?;
    let q = &resp.request.request;
    if r.json {
        // One JSON document per run: with --wait, the verdict's.
        if args.wait.is_none() {
            let mut v = serde_json::to_value(&resp).map_err(|e| CliError::user(e.to_string()))?;
            if let Some(g) = stack {
                v["range"] = serde_json::to_value(g).map_err(|e| CliError::user(e.to_string()))?;
            }
            print_json(&v)?;
        }
    } else {
        for line in requested_lines(&resp.request, resp.existing, args.wait.is_some()) {
            outln!("{line}");
        }
        if let Some(g) = stack {
            for line in range_lines(q.id, g, &status) {
                outln!("{line}");
            }
        }
        // Who will see it: a reviewer is a principal, and any of its
        // sessions reads the same inbox. One with no live session may not
        // look for a long time (ADR 0112).
        for name in &q.reviewers {
            let live = r
                .client
                .sessions(&[("principal", name.clone()), ("limit", "20".into())])
                .ok()
                .map(|resp| resp.sessions);
            if let Some(live) = live {
                outln!("{}", reviewer_line(name, &live));
            }
        }
    }
    match args.wait {
        Some(secs) => {
            super::review::wait(r, id, &q.target_ref, &super::review::Backoff::waiting(secs))
        }
        None => Ok(0),
    }
}

/// A request made from a review ref asks, by default, about landing on that
/// ref, which already holds the change. Say how to name the ref it is for.
fn already_on_target(e: CliError, rev: &str, target: &str, defaulted: bool) -> CliError {
    if defaulted && e.kind() == ErrorKind::User && e.message().contains("is already on") {
        // On `main` itself, `--ref main` would be the same refusal.
        let example = if target == "main" { "REF" } else { "main" };
        e.with_hint(format!(
            "without --ref a request is about landing on this working copy's target, \
             {target}, which already holds it; name the ref it should land on, such as \
             `leep review request {rev} --ref {example}`"
        ))
    } else {
        e
    }
}

/// What `leep review request` says: the request, then (unless it is about
/// to wait) how to follow it up.
pub fn requested_lines(e: &ReviewRequestEntry, existing: bool, waiting: bool) -> Vec<String> {
    let q = &e.request;
    let verb = if existing {
        "Already requested"
    } else {
        "Requested"
    };
    let mut out = vec![format!(
        "{verb} review of {} on {} from {} (#{})",
        short(q.changeset),
        q.target_ref,
        who_reviews(&q.reviewers),
        q.id
    )];
    if !waiting {
        out.push(format!(
            "`leep review status {} --ref {} --wait` waits for the verdict; \
             `leep review cancel {}` withdraws the request.",
            short(q.changeset),
            q.target_ref,
            q.id
        ));
    }
    out.iter().map(|l| one_line(l)).collect()
}

/// What `leep review request` adds for a request whose change lands more
/// than one changeset: that the request is about all of them, and how a
/// reviewer sees and approves them together.
pub fn range_lines(
    request: u64,
    g: &Range,
    status: &[(leep_core::ChangesetId, leep_core::api::ReviewStatusResponse)],
) -> Vec<String> {
    let mut out = vec![format!(
        "It covers the {} a land would add to {}:",
        range::size_text(g),
        g.target_ref
    )];
    out.extend(range::entry_lines(g, status, 10));
    out.push(format!(
        "Reviewers see them all with `leep review show #{request}`; \
         `leep review approve #{request}` approves them all."
    ));
    out.iter().map(|l| one_line(l)).collect()
}

/// How far back `review inbox --mine` looks unless told otherwise.
pub const MINE_SINCE_SECS: u64 = 24 * 60 * 60;

/// The `--since` window in seconds, if any: given, else [`MINE_SINCE_SECS`]
/// for `--mine` without `--all`; 0 means none.
pub fn since_window(args: &InboxArgs) -> Option<u64> {
    let window = match args.since {
        Some(s) => s,
        None if args.mine && !args.all => MINE_SINCE_SECS,
        None => 0,
    };
    (window > 0).then_some(window)
}

/// `30m`, `24h`, `7d`: a window as said back to the user.
fn window_text(secs: u64) -> String {
    match secs {
        s if s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s % 3_600 == 0 => format!("{}h", s / 3_600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

pub fn inbox(r: &Remote, args: &InboxArgs) -> Result<i32> {
    if args.open || args.by.is_some() {
        return team_inbox(r, args);
    }
    let mut me = Me::of(r.client)?.ok_or_else(|| {
        CliError::new(
            crate::error::ErrorKind::Auth,
            "review requests need a token, and none is set",
        )
        .with_hint(
            "log in with `leep auth login` (or set LEEP_TOKEN); `leep whoami` shows what is used",
        )
    })?;
    let window = since_window(args);
    let cutoff = window.map(|w| now_secs().saturating_sub(w as i64));
    let (resp, hidden, code) = match args.wait {
        None => {
            let (resp, hidden) = inbox_page(r, args, &mut me, cutoff)?;
            (resp, hidden, exit::OK)
        }
        Some(secs) => wait_for_inbox(r, args, &mut me, cutoff, &Backoff::waiting(secs))?,
    };
    let (hidden, older) = hidden;
    if r.json {
        print_json(&resp)?;
        return Ok(code);
    }
    if resp.requests.is_empty() {
        let within = window.map_or(String::new(), |w| {
            format!(" from the last {}", window_text(w))
        });
        outln!(
            "{}",
            match (args.mine, args.all) {
                (true, false) => format!("You have no open review requests{within}."),
                (true, true) => format!("You have made no review requests{within}."),
                (false, false) => format!("No review requests{within} are waiting for you."),
                (false, true) => format!("No review requests{within} name you."),
            }
        );
    }
    for e in &resp.requests {
        for line in entry_lines(e, me.name()) {
            outln!("{line}");
        }
        // Why it was rejected, so the author need not ask `review list`.
        // entry_lines already says so from the entry's verdicts; a server
        // too old to send them gets one more call, only for rejected rows.
        if !e.rejected_by.is_empty() && !e.verdicts.iter().any(|v| v.verdict == Verdict::Reject) {
            if let Ok(reviews) = r.client.reviews(&e.request.changeset) {
                for line in rejection_lines(e, &super::review::reject_reasons(&reviews)) {
                    outln!("{line}");
                }
            }
        }
    }
    if hidden > 0 {
        outln!(
            "({} you already answered not shown; `leep review inbox --all` shows them)",
            plural(hidden, "request")
        );
    }
    if older {
        let w = window.map_or(String::new(), window_text);
        outln!("(requests older than {w} not shown; `--since 7d`, or --all, shows them)");
    }
    if resp.next.is_some() {
        outln!("(more requests follow; run again with -n larger)");
    }
    Ok(code)
}

/// `inbox --open` and `--by NAME`: open requests (`--all`: any) of anyone,
/// or of NAME and the agents below it, newest first. The server filters a
/// requester by exact name, so the lineage is filtered here, reading at
/// most [`INBOX_PAGES`] pages.
fn team_inbox(r: &Remote, args: &InboxArgs) -> Result<i32> {
    let limit = args.limit.unwrap_or(DEFAULT_INBOX).max(1);
    let window = args.since.filter(|w| *w > 0);
    let cutoff = window.map(|w| now_secs().saturating_sub(w as i64));
    let by = args.by.as_deref();
    let ours = |requester: &str| {
        by.is_none_or(|n| {
            requester == n
                || requester
                    .strip_prefix(n)
                    .is_some_and(|t| t.starts_with('/'))
        })
    };
    let mut base: Vec<(&str, String)> = Vec::new();
    if !args.all {
        base.push(("open", "true".into()));
    }
    let page_size = DEFAULT_INBOX.max(limit);
    base.push(("limit", page_size.to_string()));
    let mut out = ReviewRequestsResponse {
        me: None,
        requests: Vec::new(),
        next: None,
    };
    let mut older = false;
    let mut more = false;
    // Stopped at the page limit with more to read, and how many it read.
    let mut capped = false;
    let mut read = 0;
    let mut before: Option<u64> = None;
    let mut pages = 0;
    'pages: loop {
        if pages == INBOX_PAGES {
            capped = before.is_some();
            break;
        }
        pages += 1;
        let mut query = base.clone();
        if let Some(b) = before {
            query.push(("before", b.to_string()));
        }
        let page = r.client.review_requests(&query).map_err(unsupported)?;
        for e in page.requests {
            read += 1;
            if cutoff.is_some_and(|c| e.request.created < c) {
                older = true;
                break 'pages;
            }
            if !ours(&e.request.requester) {
                continue;
            }
            if out.requests.len() == limit {
                more = true;
                break 'pages;
            }
            out.requests.push(e);
        }
        match page.next {
            Some(n) => before = Some(older_cursor(before, n)?),
            None => break,
        }
    }
    if more || capped {
        out.next = out.requests.last().map(|e| e.request.id).or(before);
    }
    if r.json {
        print_json(&out)?;
        return Ok(exit::OK);
    }
    if out.requests.is_empty() {
        let who = by.map_or(String::new(), |n| {
            format!(" by {} or its agents", one_line(n))
        });
        let what = if args.all {
            "review requests"
        } else {
            "open review requests"
        };
        match capped {
            true => outln!("No {what}{who} among the newest {read} read."),
            false => outln!("No {what}{who}."),
        }
    }
    for e in &out.requests {
        for line in entry_lines(e, None) {
            outln!("{line}");
        }
    }
    if older {
        outln!("(older requests not shown; a longer --since shows them)");
    }
    if more {
        outln!("(more requests may follow; run again with -n larger)");
    } else if capped && page_size < SERVER_PAGE_MAX {
        outln!(
            "(older requests not read: {INBOX_PAGES} pages at most; a larger -n reads \
             larger pages, up to {SERVER_PAGE_MAX})"
        );
    } else if capped {
        outln!("(older requests not read: {INBOX_PAGES} pages at most)");
    }
    Ok(exit::OK)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// One page of the inbox, without the requests `me` already answered
/// (unless `--mine` or `--all`) or made before `cutoff`: how many answered
/// ones were left out, and whether older ones were.
fn inbox_page(
    r: &Remote,
    args: &InboxArgs,
    me: &mut Me,
    cutoff: Option<i64>,
) -> Result<(ReviewRequestsResponse, (usize, bool))> {
    let (resp, hidden, older) = recent_requests(
        r.client,
        me,
        args.mine,
        args.all,
        args.limit.unwrap_or(DEFAULT_INBOX),
        cutoff,
    )
    .map_err(unsupported)?;
    Ok((resp, (hidden, older)))
}

/// [`waiting_requests`] without those made before `cutoff` (unix seconds),
/// and whether any such were met.
pub fn recent_requests(
    client: &crate::client::Client,
    me: &mut Me,
    mine: bool,
    all: bool,
    limit: usize,
    cutoff: Option<i64>,
) -> Result<(ReviewRequestsResponse, usize, bool)> {
    listed_requests(client, me, mine, all, limit, None, cutoff)
}

/// Whose requests a listing is about: a name, or the caller as the server
/// knows its token (`requester=me`, `reviewer=me`), named by the first
/// page's `me`. Saves the `whoami` a listing would otherwise ask first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Me {
    Named(String),
    Caller,
}

impl Me {
    /// [`Me::Caller`] when the server takes `me`
    /// ([`leep_core::api::FEATURE_REVIEW_REQUESTS_ME`]) and a token is set;
    /// else the token's name from `whoami`, `None` without one.
    pub fn of(client: &crate::client::Client) -> Result<Option<Me>> {
        let takes_me = client.has_token()
            && client.known_features().is_ok_and(|f| {
                f.iter()
                    .any(|f| f == leep_core::api::FEATURE_REVIEW_REQUESTS_ME)
            });
        if takes_me {
            return Ok(Some(Me::Caller));
        }
        Ok(client.whoami()?.name.map(Me::Named))
    }

    /// The name, once known.
    pub fn name(&self) -> Option<&str> {
        match self {
            Me::Named(n) => Some(n),
            Me::Caller => None,
        }
    }

    fn query(&self) -> &str {
        self.name().unwrap_or("me")
    }
}

/// Requests listed per inbox when no limit is given.
pub const DEFAULT_INBOX: usize = 50;
/// Pages an inbox reads looking for requests not yet answered.
const INBOX_PAGES: usize = 10;

/// The most requests the server sends in one page (its `MAX_LIMIT`).
const SERVER_PAGE_MAX: usize = 500;

/// Up to `limit` review requests for `me`: open ones naming it (`mine`:
/// that it made; `all`: closed ones too), newest first. Unless `mine` or
/// `all`, the requests `me` already answered are left out, and further
/// pages are read (at most [`INBOX_PAGES`]) so that answered ones do not
/// hide older unanswered ones. `next` is set when more may follow. Answers
/// the list and how many answered requests were left out.
pub fn waiting_requests(
    client: &crate::client::Client,
    me: &mut Me,
    mine: bool,
    all: bool,
    limit: usize,
) -> Result<(ReviewRequestsResponse, usize)> {
    let (resp, hidden, _) = listed_requests(client, me, mine, all, limit, None, None)?;
    Ok((resp, hidden))
}

/// [`waiting_requests`], asking the server to hold the first page up to
/// `wait` until it lists something and, for the inbox, to leave out what
/// `me` answered (`unanswered`). A server from before that answers at once
/// with every open request, and this filters them as before. Requests made
/// before `cutoff` (unix seconds) are left out; listings are newest first,
/// so the first one ends the listing, and the third value says one was met.
fn listed_requests(
    client: &crate::client::Client,
    me: &mut Me,
    mine: bool,
    all: bool,
    limit: usize,
    wait: Option<Duration>,
    cutoff: Option<i64>,
) -> Result<(ReviewRequestsResponse, usize, bool)> {
    let limit = limit.max(1);
    let mut base = vec![(
        if mine { "requester" } else { "reviewer" },
        me.query().to_string(),
    )];
    if !all {
        base.push(("open", "true".into()));
    }
    base.push(("limit", limit.to_string()));
    let filter = !mine && !all;
    if let Some(w) = wait {
        base.push(("wait", (w.as_secs_f64().ceil() as u64).max(1).to_string()));
        if filter {
            base.push(("unanswered", "true".into()));
        }
    }
    let mut out = ReviewRequestsResponse {
        me: None,
        requests: Vec::new(),
        next: None,
    };
    let mut hidden = 0;
    let mut before: Option<u64> = None;
    for _ in 0..INBOX_PAGES {
        let mut query = base.clone();
        if let Some(b) = before {
            query.push(("before", b.to_string()));
        }
        let page = client.review_requests(&query)?;
        if *me == Me::Caller {
            match &page.me {
                Some(name) => *me = Me::Named(name.clone()),
                // The server read `me` as a name after all: ask who this
                // is, and list again by name.
                None => {
                    let name = client.whoami()?.name.ok_or_else(|| {
                        CliError::new(
                            crate::error::ErrorKind::Auth,
                            "review requests need a token, and none is set",
                        )
                    })?;
                    *me = Me::Named(name);
                    return listed_requests(client, me, mine, all, limit, wait, cutoff);
                }
            }
        }
        let name = me.query().to_string();
        // Only the first page waits.
        query_wait_done(&mut base);
        for e in page.requests {
            if cutoff.is_some_and(|c| e.request.created < c) {
                out.next = None;
                return Ok((out, hidden, true));
            }
            // What waits for you is what you have not answered yet. A
            // withdrawn verdict is no answer, so the request comes back.
            if filter && answered_by(&e, &name) {
                hidden += 1;
            } else if out.requests.len() < limit {
                out.requests.push(e);
            } else {
                // A whole page was not needed: more may follow from here.
                out.next = out.requests.last().map(|e| e.request.id);
                return Ok((out, hidden, false));
            }
        }
        out.next = page.next;
        if out.requests.len() >= limit || !filter {
            break;
        }
        match page.next {
            Some(n) => before = Some(older_cursor(before, n)?),
            None => break,
        }
    }
    Ok((out, hidden, false))
}

/// Listings run newest first, so the next `before` cursor is an older
/// (smaller) request id than the one asked with; one that is not would list
/// the same requests again, counted twice.
fn older_cursor(before: Option<u64>, next: u64) -> Result<u64> {
    match before {
        Some(b) if next >= b => Err(CliError::server(format!(
            "the server answered `before={b}` with {next} as the next one, not an older \
             request; stopped rather than list the same requests again"
        ))),
        _ => Ok(next),
    }
}

fn query_wait_done(q: &mut Vec<(&str, String)>) {
    q.retain(|(k, _)| *k != "wait");
}

/// Longest one waiting listing asks the server to hold; servers cap it at
/// their long-poll bound (30 s by default) anyway.
const LONG_POLL: Duration = Duration::from_secs(30);

/// `--wait`: ask until a page lists something (exit 0) or the limit passes
/// (exit 7, nothing yet, with the last, empty, page). Each ask waits on the
/// server until a request arrives (long-poll); a server that answers at
/// once (one from before `wait`) is asked again with the backoff of
/// `review status --wait`.
fn wait_for_inbox(
    r: &Remote,
    args: &InboxArgs,
    me: &mut Me,
    cutoff: Option<i64>,
    b: &Backoff,
) -> Result<(ReviewRequestsResponse, (usize, bool), i32)> {
    let start = Instant::now();
    let mut delay = b.first;
    let mut said = false;
    loop {
        let left = b.limit.map(|l| l.saturating_sub(start.elapsed()));
        let ask = left.map_or(LONG_POLL, |l| l.min(LONG_POLL));
        let asked = Instant::now();
        let (resp, hidden, older) = listed_requests(
            r.client,
            me,
            args.mine,
            args.all,
            args.limit.unwrap_or(DEFAULT_INBOX),
            Some(ask),
            cutoff,
        )
        .map_err(unsupported)?;
        let hidden = (hidden, older);
        if !resp.requests.is_empty() {
            return Ok((resp, hidden, exit::OK));
        }
        let held = asked.elapsed() >= ask / 2;
        let left = b.limit.map(|l| l.saturating_sub(start.elapsed()));
        if left == Some(std::time::Duration::ZERO) {
            eprintln!(
                "timed out after {}s waiting for review requests",
                start.elapsed().as_secs()
            );
            return Ok((resp, hidden, exit::NOTHING_YET));
        }
        if !said {
            said = true;
            eprintln!(
                "waiting for review requests{}...",
                match b.limit {
                    Some(l) => format!(" (up to {}s)", l.as_secs()),
                    None => String::new(),
                }
            );
        }
        if held {
            delay = b.first;
            continue;
        }
        std::thread::sleep(left.map_or(delay, |l| l.min(delay)));
        delay = (delay * 2).min(b.max);
    }
}

/// Whether `me` needs to do nothing more about the request: it approved or
/// rejected the changeset, or the request was open to any reviewer and
/// someone did. The server's `unanswered` filter is the same rule.
pub fn answered_by(e: &ReviewRequestEntry, me: &str) -> bool {
    let mut by = e.approved_by.iter().chain(&e.rejected_by);
    if e.request.reviewers.is_empty() {
        by.next().is_some()
    } else {
        by.any(|n| n == me)
    }
}

pub fn cancel(r: &Remote, args: &CancelArgs) -> Result<i32> {
    let e = r
        .client
        .withdraw_review_request(args.id)
        .map_err(unsupported)?;
    if r.json {
        print_json(&e)?;
        return Ok(0);
    }
    match e.request.state {
        ReviewRequestState::Withdrawn => outln!("Withdrew review request #{}", e.request.id),
        s => outln!("Review request #{} is already {}", e.request.id, s.as_str()),
    }
    Ok(0)
}

/// Most paths an inbox entry names before `(+N)`.
const ENTRY_FILES: usize = 5;

/// `a.rs, b.rs (+3)`: the first paths a request's changeset changes and how
/// many more. `None` from an older server, which sends no paths.
fn files_line(paths: &[leep_core::RepoPath], changed: usize) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let shown: Vec<&str> = paths.iter().take(ENTRY_FILES).map(|p| p.as_str()).collect();
    let more = changed.max(paths.len()) - shown.len();
    let mut line = one_line(&shown.join(", "));
    if more > 0 {
        line.push_str(&format!(" (+{more})"));
    }
    Some(line)
}

/// One line on who a request to principal `name` reaches: its live
/// sessions by number and key, or that it has none.
pub fn reviewer_line(name: &str, live: &[leep_core::api::SessionEntry]) -> String {
    let live: Vec<_> = live
        .iter()
        .filter(|s| s.principal == name && matches!(s.state.as_str(), "active" | "idle"))
        .collect();
    if live.is_empty() {
        return format!(
            "  principal {name:?} has nothing open in Leep now: the request waits until whoever \
             uses that token runs `leep review inbox` (`leep who --principal {} --all` lists its \
             sessions)",
            one_line(name)
        );
    }
    let shown: Vec<String> = live
        .iter()
        .take(3)
        .map(|s| format!("#{} key {:?} [{}]", s.id, s.session, one_line(&s.state)))
        .collect();
    let more = if live.len() > 3 {
        format!(" (+{} more)", live.len() - 3)
    } else {
        String::new()
    };
    format!(
        "  principal {name:?} sees it in `leep review inbox` from any of its sessions: {}{more}",
        shown.join(", ")
    )
}

fn who_reviews(reviewers: &[String]) -> String {
    if reviewers.is_empty() {
        "any reviewer".into()
    } else {
        reviewers.join(", ")
    }
}

/// An older server has no `/v1/review-requests`.
fn unsupported(e: CliError) -> CliError {
    if e.kind() == ErrorKind::NotFound && e.server_code().is_none() {
        return CliError::user("this server does not take review requests; upgrade it (ADR 0086)");
    }
    e
}

/// How `leep review inbox` shows one request: a header line, then the
/// changeset's title and the requester's note, indented. `me` is named
/// "you" among those who answered.
pub fn entry_lines(e: &ReviewRequestEntry, me: Option<&str>) -> Vec<String> {
    let q = &e.request;
    let mut head = format!(
        "#{} {} {} -> {} by {}",
        q.id,
        state_word(e),
        short(q.changeset),
        q.target_ref,
        q.requester
    );
    if let Some(c) = e.created_by.as_ref().filter(|c| c.principal != q.requester) {
        head.push_str(&format!(" (created by {})", c.principal));
    }
    // ADR 0086 asks the pending paths' owners; none were asked when no
    // pending path had one.
    let whom = if q.reviewers.is_empty() {
        "any reviewer, no owner pending".to_string()
    } else {
        q.reviewers.join(", ")
    };
    head.push_str(&format!(", for {whom} ({})", utc_time(q.created)));
    if let Some(at) = q.landed_as.filter(|l| *l != q.changeset) {
        head.push_str(&format!(", landed as {}", short(at)));
    }
    if let Some(by) = e.superseded_by {
        head.push_str(&format!(", superseded by {}", short(by)));
    }
    let names = |list: &[String]| {
        list.iter()
            .map(|n| if Some(n.as_str()) == me { "you" } else { n })
            .collect::<Vec<_>>()
            .join(", ")
    };
    for (word, list) in [("approved", &e.approved_by), ("rejected", &e.rejected_by)] {
        if !list.is_empty() {
            head.push_str(&format!(", {word} by {}", names(list)));
        }
    }
    let mut out = vec![one_line(&head)];
    if let Some(t) = e.title.as_deref().filter(|t| !t.is_empty()) {
        out.push(format!("    {}", prose_line(t)));
    }
    if let Some(files) = files_line(&e.paths, e.changed) {
        out.push(format!("    files: {files}"));
    }
    // A reject is something to answer: say why, where the request is.
    for v in e.verdicts.iter().filter(|v| v.verdict == Verdict::Reject) {
        let who = if Some(v.reviewer.as_str()) == me {
            "you".to_string()
        } else {
            one_line(&v.reviewer)
        };
        let mut lines = v.comment.lines().filter(|l| !l.trim().is_empty());
        match lines.next() {
            Some(first) => out.push(format!("    rejected by {who}: {}", block(first))),
            None => out.push(format!("    rejected by {who} (no reason given)")),
        }
        out.extend(lines.map(|l| format!("      {}", block(l))));
    }
    for line in q.message.lines() {
        out.push(format!("    > {}", block(line)));
    }
    out
}

/// The word an entry leads with: a closed request's state (`landed`,
/// `withdrawn`), else what its reviewers said (`approved`, `rejected`) or
/// `open` while it waits; `superseded` or `expired` for a request closed
/// that way. A verdict does not close a request (ADR 0121):
/// `--json` still says `"state": "open"` with the `outcome` beside it.
fn state_word(e: &ReviewRequestEntry) -> &'static str {
    match (e.request.state, e.outcome()) {
        (ReviewRequestState::Open, ReviewOutcome::Approved) => "approved",
        (ReviewRequestState::Open, ReviewOutcome::Rejected) => "rejected",
        // A superseded or expired request is stored as withdrawn; say which
        // (ADR 0110).
        (_, _) => match e.closed_reason {
            Some(c @ (CloseReason::Superseded | CloseReason::Expired)) => c.as_str(),
            _ => e.request.state.as_str(),
        },
    }
}

/// `    rejected by bo: "why"` for each of a request's rejecters who gave a
/// reason (reviewer, comment, as `review::reject_reasons` gives them).
pub fn rejection_lines(e: &ReviewRequestEntry, reasons: &[(String, String)]) -> Vec<String> {
    e.rejected_by
        .iter()
        .filter_map(|who| {
            reasons
                .iter()
                .find(|(r, _)| r == who)
                .map(|(_, why)| format!("    rejected by {}: {why:?}", one_line(who)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use leep_core::api::{CreatedBy, RequestVerdict, ReviewRequest};
    use leep_core::{ChangesetId, Hash};

    use super::*;

    /// The next `before` cursor must name an older request than the one
    /// asked with, or the same requests would be listed again.
    #[test]
    fn a_listing_cursor_must_go_back() {
        assert_eq!(older_cursor(None, 9).unwrap(), 9);
        assert_eq!(older_cursor(Some(9), 4).unwrap(), 4);
        for next in [9, 12] {
            let err = older_cursor(Some(9), next).unwrap_err();
            assert!(err.to_string().contains("before=9"), "{err}");
        }
    }

    #[test]
    fn a_request_for_the_ref_that_holds_it_names_the_flag() {
        let refused = || {
            CliError::user(
                "server: invalid input: changeset abcd is already on review/x (400 Bad Request)",
            )
        };
        let e = already_on_target(refused(), "@", "review/x", true);
        let hint = e.hint().unwrap();
        assert!(hint.contains("--ref main"), "{hint}");
        assert!(hint.contains("review/x"), "{hint}");
        let on_main = already_on_target(
            CliError::user("server: invalid input: changeset abcd is already on main (400)"),
            "@",
            "main",
            true,
        );
        let hint = on_main.hint().unwrap();
        assert!(
            hint.contains("--ref REF") && !hint.contains("--ref main"),
            "{hint}"
        );
        // An explicit --ref, or another refusal, keeps its own words.
        assert_eq!(
            already_on_target(refused(), "@", "main", false).hint(),
            None
        );
        let other = CliError::user("server: no reviewers");
        assert_eq!(already_on_target(other, "@", "review/x", true).hint(), None);
    }

    fn args(mine: bool, all: bool, since: Option<u64>) -> InboxArgs {
        InboxArgs {
            mine,
            all,
            open: false,
            by: None,
            limit: None,
            since,
            wait: None,
        }
    }

    /// `--mine` looks back a day unless told otherwise; `--all` and the
    /// inbox of what waits for you look back for ever; `--since 0` too.
    #[test]
    fn the_since_window() {
        assert_eq!(
            since_window(&args(true, false, None)),
            Some(MINE_SINCE_SECS)
        );
        assert_eq!(since_window(&args(true, true, None)), None);
        assert_eq!(since_window(&args(false, false, None)), None);
        assert_eq!(since_window(&args(false, false, Some(3600))), Some(3600));
        assert_eq!(since_window(&args(true, false, Some(0))), None);
        assert_eq!(since_window(&args(true, true, Some(60))), Some(60));
        assert_eq!(window_text(86_400), "1d");
        assert_eq!(window_text(7_200), "2h");
        assert_eq!(window_text(90 * 60), "90m");
        assert_eq!(window_text(61), "61s");
        assert_eq!(crate::cli::parse_secs("7d"), Ok(7 * 86_400));
    }

    #[test]
    fn entries_show_requester_creator_reviewers_and_note() {
        let c = ChangesetId(Hash::of_blob(b"c"));
        let mut e = ReviewRequestEntry {
            request: ReviewRequest {
                id: 7,
                changeset: c,
                target_ref: "main".into(),
                requester: "ada".into(),
                reviewers: vec!["bo".into(), "rhea".into()],
                message: "api change\nsee ADR".into(),
                created: 0,
                state: ReviewRequestState::Open,
                closed: None,
                landed_as: None,
            },
            created_by: Some(CreatedBy {
                principal: "ada".into(),
                timestamp: 0,
            }),
            title: Some("core: add a field".into()),
            approved_by: Default::default(),
            rejected_by: Default::default(),
            paths: vec![],
            changed: 0,
            outcome: None,
            verdicts: Vec::new(),
            closed_reason: None,
            superseded_by: None,
        };
        let lines = entry_lines(&e, Some("bo"));
        assert_eq!(
            lines,
            [
                format!(
                    "#7 open {} -> main by ada, for bo, rhea ({})",
                    short(c),
                    utc_time(0)
                ),
                "    core: add a field".to_string(),
                "    > api change".to_string(),
                "    > see ADR".to_string(),
            ]
        );
        e.created_by.as_mut().unwrap().principal = "cy".into();
        e.request.reviewers.clear();
        let copy = ChangesetId(Hash::of_blob(b"copy"));
        e.request.state = ReviewRequestState::Landed;
        e.request.landed_as = Some(copy);
        assert_eq!(
            entry_lines(&e, None)[0],
            format!(
                "#7 landed {} -> main by ada (created by cy), for any reviewer, no owner pending ({}), landed as {}",
                short(c),
                utc_time(0),
                short(copy)
            )
        );
    }

    #[test]
    fn entries_say_who_answered_and_name_the_caller_you() {
        let c = ChangesetId(Hash::of_blob(b"c"));
        let e = ReviewRequestEntry {
            request: ReviewRequest {
                id: 3,
                changeset: c,
                target_ref: "main".into(),
                requester: "ada".into(),
                reviewers: vec!["rhea".into()],
                message: String::new(),
                created: 0,
                state: ReviewRequestState::Open,
                closed: None,
                landed_as: None,
            },
            created_by: None,
            title: None,
            approved_by: vec!["rhea".into()],
            rejected_by: vec!["bo".into()],
            paths: vec![],
            changed: 0,
            outcome: None,
            verdicts: Vec::new(),
            closed_reason: None,
            superseded_by: None,
        };
        // A reject wins, even beside the asked reviewer's approval; an
        // older server sent no outcome, so the client derives it.
        let base = format!(
            "#3 rejected {} -> main by ada, for rhea ({})",
            short(c),
            utc_time(0)
        );
        // The requester's view (--mine) names the reviewers.
        assert_eq!(
            entry_lines(&e, Some("ada")),
            [format!("{base}, approved by rhea, rejected by bo")]
        );
        // The reviewer's view (--all) says "you".
        assert_eq!(
            entry_lines(&e, Some("rhea")),
            [format!("{base}, approved by you, rejected by bo")]
        );
        assert!(answered_by(&e, "rhea") && answered_by(&e, "bo"));
        assert!(!answered_by(&e, "ada"));
        // Open to anyone: one answer answers it for everyone.
        let mut anyone = e.clone();
        anyone.request.reviewers.clear();
        assert!(answered_by(&anyone, "ada"));
        anyone.approved_by.clear();
        anyone.rejected_by.clear();
        assert!(!answered_by(&anyone, "ada"));
    }

    /// A superseded or expired request, stored as withdrawn, says which,
    /// and what replaced it.
    #[test]
    fn closed_entries_say_why() {
        let c = ChangesetId(Hash::of_blob(b"c"));
        let newer = ChangesetId(Hash::of_blob(b"newer"));
        let mut e = ReviewRequestEntry {
            request: ReviewRequest {
                id: 4,
                changeset: c,
                target_ref: "main".into(),
                requester: "ada".into(),
                reviewers: vec!["rhea".into()],
                message: String::new(),
                created: 0,
                state: ReviewRequestState::Withdrawn,
                closed: Some(5),
                landed_as: None,
            },
            created_by: None,
            title: None,
            approved_by: vec![],
            rejected_by: vec![],
            paths: vec![],
            changed: 0,
            outcome: None,
            verdicts: Vec::new(),
            closed_reason: Some(CloseReason::Superseded),
            superseded_by: Some(newer),
        };
        assert_eq!(
            entry_lines(&e, None)[0],
            format!(
                "#4 superseded {} -> main by ada, for rhea ({}), superseded by {}",
                short(c),
                utc_time(0),
                short(newer)
            )
        );
        e.closed_reason = Some(CloseReason::Expired);
        e.superseded_by = None;
        assert!(entry_lines(&e, None)[0].starts_with("#4 expired "));
        // From an older server, or a plain withdrawal.
        e.closed_reason = None;
        assert!(entry_lines(&e, None)[0].starts_with("#4 withdrawn "));
        e.closed_reason = Some(CloseReason::Unknown);
        assert!(entry_lines(&e, None)[0].starts_with("#4 withdrawn "));
    }

    #[test]
    fn entries_lead_with_the_outcome_and_show_reject_reasons() {
        let c = ChangesetId(Hash::of_blob(b"c"));
        let mut e = ReviewRequestEntry {
            request: ReviewRequest {
                id: 4,
                changeset: c,
                target_ref: "main".into(),
                requester: "ada".into(),
                reviewers: vec!["bo".into(), "rhea".into()],
                message: "please".into(),
                created: 0,
                state: ReviewRequestState::Open,
                closed: None,
                landed_as: None,
            },
            created_by: None,
            title: None,
            approved_by: vec!["rhea".into()],
            rejected_by: vec![],
            paths: vec![],
            changed: 0,
            outcome: Some(ReviewOutcome::Pending),
            verdicts: vec![RequestVerdict {
                unreadable: false,
                reviewer: "rhea".into(),
                verdict: Verdict::Approve,
                comment: "fine by me".into(),
                timestamp: 1,
            }],
            closed_reason: None,
            superseded_by: None,
        };
        // One of two named reviewers approved: still open, no reason lines.
        let lines = entry_lines(&e, Some("ada"));
        assert!(lines[0].starts_with("#4 open "), "{lines:?}");
        assert_eq!(lines[1..], ["    > please".to_string()]);
        // The server's outcome is what counts when it sends one.
        e.outcome = Some(ReviewOutcome::Approved);
        assert!(entry_lines(&e, None)[0].starts_with("#4 approved "));
        e.outcome = Some(ReviewOutcome::Rejected);
        e.rejected_by = vec!["bo".into()];
        e.verdicts.insert(
            0,
            RequestVerdict {
                unreadable: false,
                reviewer: "bo".into(),
                verdict: Verdict::Reject,
                comment: "tests missing\n\nadd one for the empty case".into(),
                timestamp: 2,
            },
        );
        let lines = entry_lines(&e, Some("bo"));
        assert!(lines[0].starts_with("#4 rejected "), "{lines:?}");
        assert_eq!(
            lines[1..],
            [
                "    rejected by you: tests missing",
                "      add one for the empty case",
                "    > please",
            ]
        );
        // Landed or withdrawn is said whatever the verdicts were.
        e.request.state = ReviewRequestState::Landed;
        assert!(entry_lines(&e, None)[0].starts_with("#4 landed "));
        e.verdicts[0].comment.clear();
        assert_eq!(
            entry_lines(&e, None)[1],
            "    rejected by bo (no reason given)"
        );
    }

    #[test]
    fn rejected_rows_give_the_reason_when_there_is_one() {
        let mut e = ReviewRequestEntry {
            request: ReviewRequest {
                id: 3,
                changeset: ChangesetId(Hash::of_blob(b"c")),
                target_ref: "main".into(),
                requester: "ada".into(),
                reviewers: vec![],
                message: String::new(),
                created: 0,
                state: ReviewRequestState::Open,
                closed: None,
                landed_as: None,
            },
            created_by: None,
            title: None,
            approved_by: vec![],
            rejected_by: vec!["bo".into(), "cy".into()],
            paths: vec![],
            changed: 0,
            outcome: None,
            verdicts: vec![],
            closed_reason: None,
            superseded_by: None,
        };
        let reasons = [("bo".to_string(), "needs a test".to_string())];
        assert_eq!(
            rejection_lines(&e, &reasons),
            ["    rejected by bo: \"needs a test\""]
        );
        e.rejected_by.clear();
        assert!(rejection_lines(&e, &reasons).is_empty());
    }

    #[test]
    fn a_request_says_how_to_follow_it_up() {
        let c = ChangesetId(Hash::of_blob(b"c"));
        let e = ReviewRequestEntry {
            request: ReviewRequest {
                id: 4,
                changeset: c,
                target_ref: "main".into(),
                requester: "ada".into(),
                reviewers: vec![],
                message: String::new(),
                created: 0,
                state: ReviewRequestState::Open,
                closed: None,
                landed_as: None,
            },
            created_by: None,
            title: None,
            approved_by: vec![],
            rejected_by: vec![],
            paths: vec![],
            changed: 0,
            outcome: None,
            verdicts: Vec::new(),
            closed_reason: None,
            superseded_by: None,
        };
        let s = short(c);
        assert_eq!(
            requested_lines(&e, false, false),
            [
                format!("Requested review of {s} on main from any reviewer (#4)"),
                format!(
                    "`leep review status {s} --ref main --wait` waits for the verdict; \
                     `leep review cancel 4` withdraws the request."
                ),
            ]
        );
        // About to wait: no advice to do what it is doing.
        assert_eq!(
            requested_lines(&e, true, true),
            [format!(
                "Already requested review of {s} on main from any reviewer (#4)"
            )]
        );
    }

    #[test]
    fn entries_name_the_first_files_and_how_many_more() {
        let p = |s: &str| leep_core::RepoPath::new(s).unwrap();
        assert_eq!(files_line(&[], 4), None);
        assert_eq!(files_line(&[p("a.rs")], 1).as_deref(), Some("a.rs"));
        let many: Vec<_> = (0..16).map(|i| p(&format!("f{i:02}"))).collect();
        assert_eq!(
            files_line(&many, 40).as_deref(),
            Some("f00, f01, f02, f03, f04 (+35)")
        );
        let c = ChangesetId(Hash::of_blob(b"c"));
        let e = ReviewRequestEntry {
            request: ReviewRequest {
                id: 9,
                changeset: c,
                target_ref: "main".into(),
                requester: "ada".into(),
                reviewers: vec!["rhea".into()],
                message: String::new(),
                created: 0,
                state: ReviewRequestState::Open,
                closed: None,
                landed_as: None,
            },
            created_by: None,
            title: Some("core: x".into()),
            approved_by: vec![],
            rejected_by: vec![],
            paths: vec![p("a.rs"), p("b.rs")],
            changed: 5,
            outcome: None,
            verdicts: Vec::new(),
            closed_reason: None,
            superseded_by: None,
        };
        assert_eq!(
            entry_lines(&e, None)[1..],
            ["    core: x", "    files: a.rs, b.rs (+3)"]
        );
    }

    #[test]
    fn a_reviewer_line_names_the_principal_and_its_session_keys() {
        let entry = |id: u64, p: &str, key: &str, state: &str| leep_core::api::SessionEntry {
            id,
            principal: p.into(),
            session: key.into(),
            agent_model: None,
            untrusted: Default::default(),
            task_key: None,
            target_ref: None,
            base: None,
            head: None,
            origin: "declared".into(),
            state: state.into(),
            stale: false,
            created: 0,
            last_seen: 0,
            expires: None,
            ended: None,
            landed_as: None,
            scope: vec![],
            claims: vec![],
            touched: vec![],
        };
        let line = reviewer_line("chrome-1", &[]);
        assert!(
            line.contains("principal \"chrome-1\" has nothing open in Leep now")
                && line.contains("whoever uses that token runs `leep review inbox`")
                && !line.contains("agent"),
            "{line}"
        );
        let line = reviewer_line(
            "chrome-1",
            &[
                entry(44, "chrome-1", "c-1", "idle"),
                entry(45, "chrome-1", "c-2", "landed"),
                entry(46, "chrome-1/w1", "c-3", "active"),
            ],
        );
        assert_eq!(
            line,
            "  principal \"chrome-1\" sees it in `leep review inbox` from any of its sessions: \
             #44 key \"c-1\" [idle]"
        );
    }
}

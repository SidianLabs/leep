//! Review requests and who created a changeset (ADR 0086, 0087).
//!
//! Requests are rows of their own store table: the server opens them for
//! the authenticated principal, lists them by reviewer or requester, and
//! closes them when their changeset, or its reviewed change, lands
//! (ADR 0087). Closing is bookkeeping a land
//! must never wait on or fail for, so the land path calls
//! [`Repo::close_landed_review_requests`] after the ref moved and ignores
//! its errors, and listing closes what a move the land path did not see
//! (a raw ref update, an import) put on the ref.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};

use bytes::Bytes;
use leep_core::api::{ReviewRequestEntry, REQUEST_ENTRY_PATHS};
use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::review_request::{
    check_request, close_reason, expired_marker, is_expired, CreatedBy, NewReviewRequest,
    ReviewRequest, ReviewRequestFilter, ReviewRequestState, CREATED_BY_KIND,
    DEFAULT_REQUEST_EXPIRY_SECS, MAX_OPEN_REQUESTS, TOO_MANY_REQUESTS_MARKER,
};
use leep_core::store::unix_now;
use leep_core::{refname, Changeset, ChangesetId, DerivedRow, Error, RepoPath, Result};

use crate::owners::OwnersResolver;
use crate::review::{CarryScope, ReviewRules};
use crate::Repo;

/// What a request entry shows about its changeset: creator and title.
type About = (Option<CreatedBy>, Option<String>);

/// Open requests of one ref a land looks at; more stay open until listed.
const LAND_CLOSE_LIMIT: usize = 500;

/// First-parent steps a land walks from its new head over the changesets
/// it added (its copies, a client's resolving commit).
const COPY_WALK_LIMIT: usize = 256;

/// Newest ref log entries read to find the head a land moved from, when the
/// land does not say ([`LandFacts::before`](crate::LandFacts::before)).
const LAND_LOG_LOOKBACK: usize = 64;

/// First-parent steps a listing walks from a ref's head looking for
/// changesets that name a requested one in `leep.rebased_from`.
const LIST_WALK_LIMIT: usize = 64;

/// Changesets of a checked squash's branch a land looks at (ADR 0087,
/// 0129): the stack it is the landing of, or else the newest of the
/// changesets its row holds.
const SQUASH_CANDIDATE_LIMIT: usize = 64;

/// What the squashes a land added close (ADR 0087, amended 2026-12-26).
#[derive(Default)]
struct SquashRules {
    /// Each squash taken as its stack, with the tip's first-parent chain.
    stacked: Vec<(ChangesetId, Vec<ChangesetId>)>,
    /// Each other squash, with the changesets its row holds, for content.
    squashed: Vec<(ChangesetId, Vec<ChangesetId>)>,
}

/// A squash the close could not work out closes nothing; said once per
/// land in the log and counted.
fn squash_left_out(z: ChangesetId, e: &Error) {
    metrics::counter!("leep_review_request_squash_errors_total").increment(1);
    tracing::warn!(squash = %z, error = %e, "a squash's review requests were left open: its rows or history could not be read");
}

/// Carry candidates one listing's walk of a ref collects before it stops.
const LIST_CANDIDATE_LIMIT: usize = 256;

/// Refs one listing walks; requests on others wait for a listing of fewer
/// refs (or filtered by `ref`) or their land's close.
const LIST_WALK_REFS: usize = 8;

/// A changeset near a ref's head that names others it was made from.
struct Hinted {
    id: ChangesetId,
    /// The server's `rebased-origin-v1` row: `id` is a copy of it.
    origin: Option<ChangesetId>,
    /// What [`Repo::carry_candidates`] finds from `id`'s hints.
    candidates: Vec<ChangesetId>,
}

/// Server-wide review request state shared by a repository's handles: the
/// expiry, and a counter bumped whenever this process opens or closes a
/// request, which `inbox --wait` readers watch instead of polling.
pub struct RequestHub {
    /// Seconds a request stays open; 0 or less never expires one.
    expiry: AtomicI64,
    changed: tokio::sync::watch::Sender<u64>,
}

impl Default for RequestHub {
    fn default() -> Self {
        RequestHub {
            expiry: AtomicI64::new(DEFAULT_REQUEST_EXPIRY_SECS),
            changed: tokio::sync::watch::channel(0).0,
        }
    }
}

impl RequestHub {
    fn bump(&self) {
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }
}

fn unsupported() -> Error {
    Error::Invalid(
        "this server's metadata store does not keep review requests (run `leep-server migrate`)"
            .into(),
    )
}

impl Repo {
    /// Close open review requests older than `secs` (`None`: never) as
    /// expired when they are next read. Shared by every clone.
    pub fn with_review_request_expiry(self, secs: Option<i64>) -> Self {
        self.review_hub
            .expiry
            .store(secs.unwrap_or(0).max(0), Ordering::Relaxed);
        self
    }

    /// See [`Repo::with_review_request_expiry`].
    pub fn review_request_expiry(&self) -> Option<i64> {
        Some(self.review_hub.expiry.load(Ordering::Relaxed)).filter(|s| *s > 0)
    }

    /// Changes whenever this process opens or closes a review request: what
    /// a waiting inbox listing waits on before it lists again. Requests
    /// opened through another server are seen by the waiter's own rechecks.
    pub fn review_requests_changed(&self) -> tokio::sync::watch::Receiver<u64> {
        self.review_hub.changed.subscribe()
    }

    /// [`Repo::create_changeset`], recording `principal` as the creator in a
    /// `created-by-v1` row written only by the store write that inserts the
    /// changeset, atomically with it: posting the bytes of a changeset that
    /// is already stored (an old commit, a server-made one, one stored
    /// without authentication) never makes the poster its creator, and of
    /// concurrent posts exactly the first records one. `None` (no
    /// authentication) records nothing.
    pub async fn create_changeset_by(
        &self,
        cs: Changeset,
        principal: Option<&str>,
    ) -> Result<ChangesetId> {
        let Some(principal) = principal else {
            return self.create_changeset(cs).await;
        };
        let (cs, id) = crate::repo::changeset_id(cs).await?;
        let if_new = vec![created_by_row(id, principal)];
        self.store_changeset_as(cs, id, true, Vec::new(), if_new)
            .await
    }

    /// Who created `id`, if a server recorded it. A row that does not
    /// decode counts as absent.
    pub async fn created_by(&self, id: ChangesetId) -> Result<Option<CreatedBy>> {
        let row = self.meta().get_derived(CREATED_BY_KIND, &id.0).await?;
        Ok(row.and_then(|b| CreatedBy::decode(&b).ok()))
    }

    /// Who created `id` or, for a copy the server made by rebasing, the
    /// nearest changeset of its rebase chain that has a creator: the agent
    /// whose work it is. A busy ref's lands are mostly such copies.
    pub async fn created_by_through_rebases(&self, id: ChangesetId) -> Result<Option<CreatedBy>> {
        let mut chain = vec![id];
        chain.extend(self.rebase_chain(id).await?);
        self.created_by_among(&chain).await
    }

    /// [`Self::created_by_through_rebases`] for an answer that goes on past
    /// a `rebased-origin-v1` row that does not decode: the chain ends there,
    /// and `at` notes the row.
    pub(crate) async fn created_by_past_damage(
        &self,
        id: ChangesetId,
        at: &'static str,
    ) -> Result<Option<CreatedBy>> {
        let mut chain = vec![id];
        chain.extend(self.rebase_chain_past_damage(id, at).await?);
        self.created_by_among(&chain).await
    }

    /// The first of `chain` with a recorded creator.
    async fn created_by_among(&self, chain: &[ChangesetId]) -> Result<Option<CreatedBy>> {
        let keys: Vec<_> = chain.iter().map(|c| c.0).collect();
        Ok(self
            .meta()
            .get_derived_many(CREATED_BY_KIND, &keys)
            .await?
            .into_iter()
            .flatten()
            .find_map(|b| CreatedBy::decode(&b).ok()))
    }

    /// Open a review request, or answer the open one of the same requester,
    /// changeset, ref and reviewers (true). The changeset must exist and
    /// not be on the ref already. `rules` are the review policy's, for
    /// closing landed requests before the cap is checked.
    pub async fn request_review(
        &self,
        mut req: NewReviewRequest,
        rules: Option<&ReviewRules>,
    ) -> Result<(ReviewRequest, bool)> {
        if !self.meta().supports_review_requests() {
            return Err(unsupported());
        }
        req.reviewers.sort();
        req.reviewers.dedup();
        check_request(&req)?;
        refname::validate(&req.target_ref)?;
        self.get_changeset(req.changeset).await?;
        // A missing ref is fine only where a land policy will judge the land
        // that creates it: the first change of a protected ref needs review
        // too. Anywhere else nothing could ever close the request.
        match self.meta().get_ref(&req.target_ref).await? {
            None if !self
                .land_policy()
                .is_some_and(|p| p.applies_to(&req.target_ref)) =>
            {
                return Err(Error::NotFound(format!(
                    "ref {} does not exist; a review request names the ref its change would land on",
                    req.target_ref
                )));
            }
            Some(head) if self.on_first_parent_of(req.changeset, head).await? => {
                return Err(Error::Invalid(format!(
                    "changeset {} is already on {}",
                    req.changeset, req.target_ref
                )));
            }
            _ => {}
        }
        let same = self
            .meta()
            .list_review_requests(&ReviewRequestFilter {
                requester: Some(req.requester.clone()),
                changeset: Some(req.changeset),
                target_ref: Some(req.target_ref.clone()),
                states: vec![ReviewRequestState::Open],
                // The cap bounds them, so this sees every open one.
                limit: MAX_OPEN_REQUESTS,
                ..Default::default()
            })
            .await?;
        if let Some(r) = same.into_iter().find(|r| r.reviewers == req.reviewers) {
            return Ok((r, true));
        }
        self.supersede_review_requests(&req).await?;
        self.check_open_requests(&req.requester, rules).await?;
        let made = self.meta().put_review_request(&req).await?;
        self.review_hub.bump();
        Ok((made, false))
    }

    /// Close the requester's open requests for `req`'s ref whose changeset
    /// is on the first-parent chain of `req.changeset` and that were opened
    /// before `req.changeset` was created, as superseded by it: the
    /// requester worked on after asking and asks again, so the older request
    /// asks about a state nobody should review any more. Stored as a
    /// withdrawal naming the newer changeset (see
    /// [`leep_core::review_request::close_reason`]).
    ///
    /// The creation time (the `created-by-v1` row, through server rebases)
    /// keeps a stack asked about entry by entry open: its changesets all
    /// existed before the first request. A changeset with no creator row
    /// (made without authentication) supersedes nothing. Requests about
    /// other work, other refs or other requesters stay open, as does one
    /// for the same changeset, and one that names a reviewer the new request
    /// does not ask (it still needs that reviewer). Returns how many it
    /// closed.
    async fn supersede_review_requests(&self, req: &NewReviewRequest) -> Result<u64> {
        let Some(made) = self
            .created_by_through_rebases(req.changeset)
            .await
            .ok()
            .flatten()
        else {
            return Ok(0);
        };
        let older = self
            .meta()
            .list_review_requests(&ReviewRequestFilter {
                requester: Some(req.requester.clone()),
                target_ref: Some(req.target_ref.clone()),
                states: vec![ReviewRequestState::Open],
                limit: MAX_OPEN_REQUESTS,
                ..Default::default()
            })
            .await?;
        let mut closed = 0;
        let now = unix_now();
        for r in older {
            // The newer request must ask everyone the older one asked:
            // otherwise a reviewer whose approval the work still needs
            // loses the only request telling them.
            let covered =
                req.reviewers.is_empty() || r.reviewers.iter().all(|x| req.reviewers.contains(x));
            if r.changeset == req.changeset
                || !covered
                || r.created >= made.timestamp
                || !self
                    .on_first_parent_of(r.changeset, req.changeset)
                    .await
                    .unwrap_or(false)
            {
                continue;
            }
            if self
                .meta()
                .close_review_request(
                    r.id,
                    ReviewRequestState::Withdrawn,
                    Some(req.changeset),
                    now,
                )
                .await?
            {
                metrics::counter!("leep_review_requests_closed_total", "state" => "superseded")
                    .increment(1);
                closed += 1;
            }
        }
        if closed > 0 {
            self.review_hub.bump();
        }
        Ok(closed)
    }

    /// Close `r` as expired if it is open past the expiry; `r` is updated to
    /// what the store holds when another closer won.
    async fn expire_if_due(&self, r: &mut ReviewRequest, now: i64) -> Result<()> {
        if !is_expired(r, self.review_request_expiry(), now) {
            return Ok(());
        }
        if self
            .meta()
            .close_review_request(r.id, ReviewRequestState::Withdrawn, expired_marker(r), now)
            .await?
        {
            metrics::counter!("leep_review_requests_closed_total", "state" => "expired")
                .increment(1);
            self.review_hub.bump();
            r.state = ReviewRequestState::Withdrawn;
            r.closed = Some(now);
            r.landed_as = expired_marker(r);
        } else if let Some(fresh) = self.meta().get_review_request(r.id).await? {
            *r = fresh;
        }
        Ok(())
    }

    /// Refuse a requester at [`MAX_OPEN_REQUESTS`] open requests. At the
    /// cap, a listing first closes the ones that landed by a move the land
    /// path did not report, so only requests really waiting count.
    async fn check_open_requests(
        &self,
        requester: &str,
        rules: Option<&ReviewRules>,
    ) -> Result<()> {
        let filter = ReviewRequestFilter {
            requester: Some(requester.to_string()),
            states: vec![ReviewRequestState::Open],
            limit: MAX_OPEN_REQUESTS,
            ..Default::default()
        };
        if self.meta().list_review_requests(&filter).await?.len() < MAX_OPEN_REQUESTS
            || self.review_requests(&filter, rules).await?.0.len() < MAX_OPEN_REQUESTS
        {
            return Ok(());
        }
        Err(Error::Invalid(format!(
            "{requester} has {MAX_OPEN_REQUESTS} {TOO_MANY_REQUESTS_MARKER}; withdraw some \
             (`leep review cancel`) or wait for them to land"
        )))
    }

    /// The requests `filter` matches, and the `before` of the next page
    /// when this one was full. Open ones whose change is now on their ref
    /// are closed as landed first (a move the land path did not report,
    /// such as a raw ref update, or a close it missed), and left out when
    /// only open ones were asked for: a changeset on the ref's first-parent
    /// chain, or one that a changeset among the newest
    /// [`LIST_WALK_LIMIT`] there copies (the server's row) or names and
    /// lands the reviewed change of (ADR 0087). `rules` are the review
    /// policy's; without them no auto rule holds, which closes less.
    pub async fn review_requests(
        &self,
        filter: &ReviewRequestFilter,
        rules: Option<&ReviewRules>,
    ) -> Result<(Vec<ReviewRequest>, Option<u64>)> {
        if !self.meta().supports_review_requests() {
            return Err(unsupported());
        }
        let default_rules = ReviewRules::default();
        let rules = rules.unwrap_or(&default_rules);
        let mut reqs = self.meta().list_review_requests(filter).await?;
        let next = reqs
            .last()
            .map(|r| r.id)
            .filter(|_| filter.limit > 0 && reqs.len() >= filter.limit);
        let mut heads: HashMap<String, Option<ChangesetId>> = HashMap::new();
        let mut walks: HashMap<String, Vec<Hinted>> = HashMap::new();
        // One per walked ref: the `carry` lines of its head, as a land
        // there judges a carried verdict (ADR 0092).
        let mut owners: HashMap<String, Option<OwnersResolver<'_>>> = HashMap::new();
        let now = unix_now();
        for r in reqs.iter_mut() {
            if r.state != ReviewRequestState::Open {
                continue;
            }
            let head = match heads.get(&r.target_ref) {
                Some(h) => *h,
                None => {
                    let h = self.meta().get_ref(&r.target_ref).await?;
                    heads.insert(r.target_ref.clone(), h);
                    h
                }
            };
            let Some(head) = head else { continue };
            // A changeset that cannot be judged (collected, unreadable)
            // stays open: listing is no place to fail.
            let mut landed_as = None;
            if self
                .on_first_parent_of(r.changeset, head)
                .await
                .unwrap_or(false)
            {
                landed_as = Some(r.changeset);
            } else {
                if !walks.contains_key(&r.target_ref) {
                    if walks.len() >= LIST_WALK_REFS {
                        continue;
                    }
                    let walk = self.hinted_below(head).await;
                    walks.insert(r.target_ref.clone(), walk);
                    owners.insert(
                        r.target_ref.clone(),
                        OwnersResolver::new(self, Some(head)).await.ok(),
                    );
                }
                let merges = self.carry_merges(&r.target_ref);
                let mut scope = match owners.get_mut(&r.target_ref).and_then(Option::as_mut) {
                    Some(resolver) => CarryScope::for_ref(merges, Some(resolver)),
                    // The head's tree is unreadable: identical changes only,
                    // the strictest any `OWNERS` file could ask for.
                    None => CarryScope::for_ref(false, None),
                };
                // Oldest first: the changeset that first put it there.
                for h in walks[&r.target_ref].iter().rev() {
                    if h.origin == Some(r.changeset)
                        || (h.candidates.contains(&r.changeset)
                            && self
                                .lands_reviewed_change(r.changeset, h.id, rules, &mut scope)
                                .await
                                .unwrap_or(false))
                    {
                        landed_as = Some(h.id);
                        break;
                    }
                }
            }
            if landed_as.is_none() {
                continue;
            }
            if self
                .meta()
                .close_review_request(r.id, ReviewRequestState::Landed, landed_as, now)
                .await?
            {
                metrics::counter!("leep_review_requests_closed_total", "state" => "landed")
                    .increment(1);
                self.review_hub.bump();
                r.state = ReviewRequestState::Landed;
                r.closed = Some(now);
                r.landed_as = landed_as;
            } else if let Some(fresh) = self.meta().get_review_request(r.id).await? {
                *r = fresh;
            }
        }
        // What did not land and waited past the expiry closes as expired.
        for r in reqs.iter_mut() {
            self.expire_if_due(r, now).await?;
        }
        if !filter.states.is_empty() {
            reqs.retain(|r| filter.states.contains(&r.state));
        }
        Ok((reqs, next))
    }

    /// The changesets among the newest [`LIST_WALK_LIMIT`] on `head`'s
    /// first-parent chain that name others in `leep.rebased_from`, newest
    /// first, until [`LIST_CANDIDATE_LIMIT`] candidates are collected. A
    /// read that fails ends the walk with what it found: listing is no
    /// place to fail.
    async fn hinted_below(&self, head: ChangesetId) -> Vec<Hinted> {
        let mut out = Vec::new();
        let mut total = 0;
        let mut cur = Some(head);
        for _ in 0..LIST_WALK_LIMIT {
            let Some(id) = cur else { break };
            let Ok(cs) = self.get_changeset(id).await else {
                break;
            };
            cur = cs.parents.first().copied();
            if !cs.extra.contains_key(EXTRA_REBASED_FROM) {
                continue;
            }
            let origin = match self.rebased_origin(id).await {
                Ok(origin) => origin,
                // Its candidates, from the changeset's own hints, still
                // count; only the row's own word is lost.
                Err(Error::Encoding(_)) => {
                    self.note_damaged_origin(id, "review_requests");
                    None
                }
                Err(_) => break,
            };
            let Ok(candidates) = self.carry_candidates(id).await else {
                break;
            };
            total += candidates.len();
            out.push(Hinted {
                id,
                origin,
                candidates,
            });
            if total >= LIST_CANDIDATE_LIMIT {
                break;
            }
        }
        out
    }

    /// Request `id`, closed as expired first if it waited past the expiry.
    pub async fn review_request(&self, id: u64) -> Result<ReviewRequest> {
        if !self.meta().supports_review_requests() {
            return Err(unsupported());
        }
        let mut r = self
            .meta()
            .get_review_request(id)
            .await?
            .ok_or_else(|| Error::NotFound(format!("review request {id}")))?;
        self.expire_if_due(&mut r, unix_now()).await?;
        Ok(r)
    }

    /// Withdraw request `id` if it is open; answer it as it is now either
    /// way. Who may is the caller's decision.
    pub async fn withdraw_review_request(&self, id: u64) -> Result<ReviewRequest> {
        let r = self.review_request(id).await?;
        if r.state == ReviewRequestState::Open
            && self
                .meta()
                .close_review_request(id, ReviewRequestState::Withdrawn, None, unix_now())
                .await?
        {
            metrics::counter!("leep_review_requests_closed_total", "state" => "withdrawn")
                .increment(1);
            self.review_hub.bump();
        }
        self.review_request(id).await
    }

    /// Close the open requests of `target_ref` that a land of `submitted`,
    /// which put `landed` at the head, satisfied (ADR 0086, 0087): the
    /// submitted changeset, the changesets of its stack (as themselves or as
    /// the copies the land replayed them as), anything else now on the
    /// head's first-parent chain, and changesets that a changeset Z the land
    /// added names in `leep.rebased_from` when either
    ///
    /// - Z lands their reviewed change, judged by content alone as a carried
    ///   verdict is ([`Repo::lands_reviewed_change`]), so a forged hint
    ///   closes nothing whose reviewed change did not land; or
    /// - `actor`, who ran the land, made the request, and the ref log entry
    ///   of the move to `landed` names `actor`: a requester may withdraw
    ///   their own request anyway, and this covers a stack entry whose
    ///   reviewed file a lower entry also changed.
    ///
    /// The changesets the land added are found from the newest ref log
    /// entry of the move to `landed` (the first-parent chain down to the
    /// head it moved from). Without one (a land that moved nothing: already
    /// on the ref, a replayed land id; or a log out of reach), `landed` and
    /// the server copies directly below it are checked by content and copy
    /// row only, since they may be other agents' lands. Returns how many it
    /// closed. Callers ignore its errors: the
    /// land has happened whatever this does.
    pub async fn close_landed_review_requests(
        &self,
        target_ref: &str,
        submitted: ChangesetId,
        landed: ChangesetId,
        actor: Option<&str>,
        rules: Option<&ReviewRules>,
    ) -> Result<u64> {
        self.close_landed_review_requests_with(target_ref, submitted, landed, actor, rules, None)
            .await
    }

    /// [`close_landed_review_requests`](Self::close_landed_review_requests)
    /// given the head the land moved from, as
    /// [`LandFacts::before`](crate::LandFacts::before) has it: a land that
    /// moved the ref itself is the ref log entry of that move, made by
    /// `actor`, so the log is not read for it. `None` (the land moved
    /// nothing, or does not know that it did) reads the log.
    pub async fn close_landed_review_requests_with(
        &self,
        target_ref: &str,
        submitted: ChangesetId,
        landed: ChangesetId,
        actor: Option<&str>,
        rules: Option<&ReviewRules>,
        before: Option<Option<ChangesetId>>,
    ) -> Result<u64> {
        if !self.meta().supports_review_requests() {
            return Ok(0);
        }
        let default_rules = ReviewRules::default();
        let rules = rules.unwrap_or(&default_rules);
        let open = self
            .meta()
            .list_review_requests(&ReviewRequestFilter {
                target_ref: Some(target_ref.to_string()),
                states: vec![ReviewRequestState::Open],
                limit: LAND_CLOSE_LIMIT,
                ..Default::default()
            })
            .await?;
        if open.is_empty() {
            return Ok(0);
        }
        let mut copies = HashMap::new();
        let mut named = Vec::new();
        // The added changesets and their origins, for the squash rule,
        // worked out only once a request is left that the rules before it
        // did not close.
        let mut added_with_origin = Vec::new();
        let mut squashes: Option<SquashRules> = None;
        let (added, logged_by, from) = self.land_added(target_ref, landed, before, actor).await?;
        // The requester rule needs the move to be this actor's own: an
        // older entry by someone else (a re-land of their changeset) or no
        // entry at all grants nothing beyond content.
        let requester_rule = actor.is_some() && logged_by.as_deref() == actor;
        // The ref's carry rules as the land was judged: the head it moved
        // from, so a stack that adds `carry identical` (or `carry merged`)
        // closes requests as its own land carried verdicts (ADR 0092).
        // Without the log entry, the head the land made.
        let pre_land = from.unwrap_or(Some(landed));
        let mut owners = OwnersResolver::new(self, pre_land).await.ok();
        let mut scope = match owners.as_mut() {
            Some(o) => CarryScope::for_ref(self.carry_merges(target_ref), Some(o)),
            // Unreadable: identical changes only, the strictest any
            // `OWNERS` file could ask for.
            None => CarryScope::for_ref(false, None),
        };
        for z in added {
            let mut origin = None;
            match self.rebased_origin(z).await {
                Ok(Some(o)) => {
                    origin = Some(o);
                    copies.entry(o).or_insert(z);
                }
                Ok(None) => {}
                // Closed by its hints below, or left open.
                Err(Error::Encoding(_)) => self.note_damaged_origin(z, "review_requests"),
                Err(e) => return Err(e),
            }
            let candidates = self.carry_candidates(z).await?;
            if !candidates.is_empty() {
                named.push((z, candidates));
            }
            added_with_origin.push((z, origin));
        }
        let now = unix_now();
        let mut closed = 0;
        for r in open {
            let mut landed_as = if r.changeset == submitted || r.changeset == landed {
                Some(landed)
            } else if let Some(copy) = copies.get(&r.changeset) {
                Some(*copy)
            } else if self
                .on_first_parent_of(r.changeset, landed)
                .await
                .unwrap_or(false)
            {
                Some(r.changeset)
            } else {
                None
            };
            // Oldest first: the changeset that first put it there.
            for (z, candidates) in named.iter().rev() {
                if landed_as.is_some() {
                    break;
                }
                if !candidates.contains(&r.changeset) {
                    continue;
                }
                if (requester_rule && actor == Some(r.requester.as_str()))
                    || self
                        .lands_reviewed_change(r.changeset, *z, rules, &mut scope)
                        .await
                        .unwrap_or(false)
                {
                    landed_as = Some(*z);
                }
            }
            if landed_as.is_none() && squashes.is_none() {
                squashes = Some(
                    self.squash_rules(&added_with_origin, rules, &mut scope)
                        .await,
                );
            }
            let (stacked, squashed) = match &squashes {
                Some(sq) => (&sq.stacked[..], &sq.squashed[..]),
                None => (&[][..], &[][..]),
            };
            for (z, chain) in stacked.iter().rev() {
                if landed_as.is_some() {
                    break;
                }
                if chain.contains(&r.changeset) {
                    landed_as = Some(*z);
                }
            }
            for (z, holds) in squashed.iter().rev() {
                if landed_as.is_some() {
                    break;
                }
                if holds.contains(&r.changeset)
                    && self
                        .lands_reviewed_change(r.changeset, *z, rules, &mut scope)
                        .await
                        .unwrap_or(false)
                {
                    landed_as = Some(*z);
                }
            }
            if landed_as.is_none() {
                continue;
            }
            if self
                .meta()
                .close_review_request(r.id, ReviewRequestState::Landed, landed_as, now)
                .await?
            {
                closed += 1;
            }
        }
        if closed > 0 {
            metrics::counter!("leep_review_requests_closed_total", "state" => "landed")
                .increment(closed);
            self.review_hub.bump();
        }
        Ok(closed)
    }

    /// What the squashes among `added` (newest first, each with its
    /// server copy's origin) close, by [`Repo::squash_landing`]: a squash
    /// whose claim the server checked (its `squash-of-v1` row) lands its
    /// branch, so what landing the tip as a stack would close, it closes
    /// (`stacked`); one that is not taken as its stack offers the newest
    /// changesets its row holds to the content rule (`squashed`). Never
    /// the requester rule. Never fails: a squash whose rows or history
    /// cannot be read (a tip swept after its branch was deleted, a store
    /// error) is logged and closes nothing, and the other rules and
    /// squashes go on.
    async fn squash_rules(
        &self,
        added: &[(ChangesetId, Option<ChangesetId>)],
        rules: &ReviewRules,
        scope: &mut CarryScope<'_, '_>,
    ) -> SquashRules {
        let mut out = SquashRules::default();
        for &(z, origin) in added {
            let row = match self.squash_of(z).await {
                Ok(Some(row)) => row,
                Ok(None) => continue,
                Err(e) => {
                    squash_left_out(z, &e);
                    continue;
                }
            };
            match self.squash_landing(z, origin, rules, scope).await {
                Ok(Some(chain)) => out.stacked.push((z, chain)),
                Ok(None) => {
                    let mut holds = row.holds;
                    holds.truncate(SQUASH_CANDIDATE_LIMIT);
                    out.squashed.push((z, holds));
                }
                Err(e) => squash_left_out(z, &e),
            }
        }
        out
    }

    /// The changesets a land of the squash `z` lands as a stack: its tip and
    /// the tip's first-parent chain down to the squash's parent, as a land
    /// of the tip would put on the ref's first-parent chain. `z` must pass
    /// [`Repo::squash_stack`]; a server copy of a squash that does not (its
    /// new parent is not in the tip's history) is taken as its original
    /// when it lands the original's reviewed change, as a rebase is.
    /// `None` when neither holds: a changeset of the branch then closes by
    /// content only.
    async fn squash_landing(
        &self,
        z: ChangesetId,
        origin: Option<ChangesetId>,
        rules: &ReviewRules,
        scope: &mut CarryScope<'_, '_>,
    ) -> Result<Option<Vec<ChangesetId>>> {
        let mut stack = self.squash_stack(z, SQUASH_CANDIDATE_LIMIT).await?;
        if let (None, Some(s)) = (&stack, origin) {
            if self.squash_of(s).await?.is_some()
                && self
                    .lands_reviewed_change(s, z, rules, scope)
                    .await
                    .unwrap_or(false)
            {
                stack = self.squash_stack(s, SQUASH_CANDIDATE_LIMIT).await?;
            }
        }
        let Some((tip, all)) = stack else {
            return Ok(None);
        };
        let all: HashSet<ChangesetId> = all.into_iter().collect();
        let mut chain = Vec::new();
        let mut cur = Some(tip);
        while let Some(c) = cur.filter(|c| all.contains(c)) {
            chain.push(c);
            cur = self.get_changeset(c).await?.parents.first().copied();
        }
        Ok(Some(chain))
    }

    /// The changesets a land that moved `target_ref` to `landed` added,
    /// newest first, and the actor of the ref log entry they come from:
    /// `landed`'s first-parent chain down to the head the newest entry
    /// moving the ref to `landed` says it moved from, at most
    /// [`COPY_WALK_LIMIT`]. Without such an entry among the newest
    /// [`LAND_LOG_LOOKBACK`] (the land moved nothing, or the log is out of
    /// reach), `landed` and the server copies directly below it, with no
    /// actor. Also the head the entry moved from (`Some(None)` for a ref the
    /// land created), `None` without an entry. With `before`, the land made
    /// the move itself as `actor`, which is what its entry says.
    async fn land_added(
        &self,
        target_ref: &str,
        landed: ChangesetId,
        before: Option<Option<ChangesetId>>,
        actor: Option<&str>,
    ) -> Result<(
        Vec<ChangesetId>,
        Option<String>,
        Option<Option<ChangesetId>>,
    )> {
        let (from, logged_by) = match before {
            Some(old) => (Some(old), actor.map(str::to_string)),
            None => {
                let log = self
                    .meta()
                    .ref_log(Some(target_ref), None, LAND_LOG_LOOKBACK)
                    .await
                    .unwrap_or_default();
                let entry = log.iter().find(|e| e.new == Some(landed));
                (entry.map(|e| e.old), entry.and_then(|e| e.actor.clone()))
            }
        };
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = Some(landed);
        while let Some(id) = cur.filter(|_| out.len() < COPY_WALK_LIMIT) {
            if !seen.insert(id) {
                break;
            }
            match from {
                Some(old) if old == Some(id) => break,
                None if id != landed => match self.rebased_origin(id).await {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    // A row is there, so it is a server copy: go on.
                    Err(Error::Encoding(_)) => self.note_damaged_origin(id, "review_requests"),
                    Err(e) => return Err(e),
                },
                _ => {}
            }
            out.push(id);
            cur = match self.get_changeset(id).await {
                Ok(cs) => cs.parents.first().copied(),
                Err(Error::NotFound(_)) => None,
                Err(e) => return Err(e),
            };
        }
        Ok((out, logged_by, from))
    }

    /// The refs among `names` whose first-parent chain holds `id`, in the
    /// order given: where a verdict on `id` no longer decides a land.
    pub async fn refs_holding(&self, id: ChangesetId, names: &[String]) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for name in names {
            let Some(head) = self.meta().get_ref(name).await? else {
                continue;
            };
            if self.on_first_parent_of(id, head).await.unwrap_or(false) {
                out.push(name.clone());
            }
        }
        Ok(out)
    }

    /// Whether `id` is on `head`'s first-parent chain: logarithmic in the
    /// distance, unlike a full ancestry search.
    async fn on_first_parent_of(&self, id: ChangesetId, head: ChangesetId) -> Result<bool> {
        if id == head {
            return Ok(true);
        }
        let target = self.generation(id).await?;
        if self.generation(head).await? <= target {
            return Ok(false);
        }
        self.on_first_parent_chain(id, target, head).await
    }

    /// `reqs` with what a reviewer wants to see about each changeset: who
    /// created it, its title and the paths it changes, read in two batches.
    /// For an open request the paths are those of every changeset landing
    /// it on its target now would add, which `leep review approve`
    /// approves together, so a reviewer sees each file they approve and
    /// not only the tip's; past [`REQUEST_STACK_CAP`] changesets, and for a
    /// closed request, the tip's own.
    pub async fn review_request_entries(
        &self,
        reqs: Vec<ReviewRequest>,
    ) -> Result<Vec<ReviewRequestEntry>> {
        let mut ids: Vec<ChangesetId> = reqs.iter().map(|r| r.changeset).collect();
        ids.sort();
        ids.dedup();
        let changesets = self.meta().get_changesets(&ids).await?;
        let keys: Vec<_> = ids.iter().map(|id| id.0).collect();
        let rows = self.meta().get_derived_many(CREATED_BY_KIND, &keys).await?;
        let mut about: HashMap<ChangesetId, About> = HashMap::new();
        let mut changes: HashMap<ChangesetId, Vec<RepoPath>> = HashMap::new();
        for ((id, cs), row) in ids.iter().zip(changesets).zip(rows) {
            let title = cs
                .as_ref()
                .map(|c| c.message.lines().next().unwrap_or("").to_string());
            if let Some(c) = cs {
                changes.insert(*id, c.changes.keys().cloned().collect());
            }
            let by = row.and_then(|b| CreatedBy::decode(&b).ok());
            about.insert(*id, (by, title));
        }
        let stacks = self.request_stacks(&reqs).await?;
        let below: Vec<ChangesetId> = {
            let mut v: Vec<_> = stacks
                .values()
                .flatten()
                .filter(|id| !changes.contains_key(*id))
                .copied()
                .collect();
            v.sort();
            v.dedup();
            v
        };
        for (id, cs) in below.iter().zip(self.meta().get_changesets(&below).await?) {
            if let Some(c) = cs {
                changes.insert(*id, c.changes.keys().cloned().collect());
            }
        }
        let paths_of = |tip: ChangesetId, target: &str| -> (Vec<RepoPath>, usize) {
            let stack = stacks.get(&(tip, target.to_string()));
            let all: std::collections::BTreeSet<&RepoPath> = stack
                .map_or(&[tip][..], |s| &s[..])
                .iter()
                .filter_map(|id| changes.get(id))
                .flatten()
                .collect();
            let shown = all.iter().take(REQUEST_ENTRY_PATHS).map(|p| (*p).clone());
            (shown.collect(), all.len())
        };
        Ok(reqs
            .into_iter()
            .map(|mut request| {
                let (created_by, title) =
                    about.get(&request.changeset).cloned().unwrap_or_default();
                let (paths, changed) = paths_of(request.changeset, &request.target_ref);
                let (closed_reason, superseded_by) = close_reason(&request);
                // `landed_as` of a withdrawn row only tells the reasons
                // apart; on the wire it would read as a land.
                if request.state != ReviewRequestState::Landed {
                    request.landed_as = None;
                }
                ReviewRequestEntry {
                    request,
                    created_by,
                    title,
                    approved_by: Vec::new(),
                    rejected_by: Vec::new(),
                    paths,
                    changed,
                    outcome: None,
                    verdicts: Vec::new(),
                    closed_reason,
                    superseded_by,
                }
            })
            .collect())
    }
}

/// Most changesets of a stack whose paths a review request lists.
pub const REQUEST_STACK_CAP: usize = 64;

impl Repo {
    /// Each open request's stack, keyed by its changeset and target: what
    /// landing the changeset on the target's head would add, nearest the
    /// tip first. Left out when it is empty (the head has it), longer than
    /// [`REQUEST_STACK_CAP`], or the target is gone.
    async fn request_stacks(
        &self,
        reqs: &[ReviewRequest],
    ) -> Result<HashMap<(ChangesetId, String), Vec<ChangesetId>>> {
        let mut heads: HashMap<&str, Option<ChangesetId>> = HashMap::new();
        let mut out = HashMap::new();
        for r in reqs.iter().filter(|r| r.state == ReviewRequestState::Open) {
            let key = (r.changeset, r.target_ref.clone());
            if out.contains_key(&key) {
                continue;
            }
            let head = match heads.get(r.target_ref.as_str()) {
                Some(h) => *h,
                None => {
                    let h = self.meta().get_ref(&r.target_ref).await?;
                    heads.insert(&r.target_ref, h);
                    h
                }
            };
            let Some(head) = head else { continue };
            if let Some(stack) = self.landing_stack(r.changeset, head).await? {
                if !stack.is_empty() {
                    out.insert(key, stack);
                }
            }
        }
        Ok(out)
    }

    /// What landing `tip` on a ref at `head` would add, nearest the tip
    /// first; `None` past [`REQUEST_STACK_CAP`] changesets.
    async fn landing_stack(
        &self,
        tip: ChangesetId,
        head: ChangesetId,
    ) -> Result<Option<Vec<ChangesetId>>> {
        let mut out = Vec::new();
        let mut seen = HashSet::from([tip]);
        let mut queue = std::collections::VecDeque::from([tip]);
        while let Some(id) = queue.pop_front() {
            if id == head || self.is_ancestor(id, head).await? {
                continue;
            }
            if out.len() == REQUEST_STACK_CAP {
                return Ok(None);
            }
            out.push(id);
            let parents = match self.get_changeset(id).await {
                Ok(cs) => cs.parents,
                Err(Error::NotFound(_)) => continue,
                Err(e) => return Err(e),
            };
            for p in parents {
                if seen.insert(p) {
                    queue.push_back(p);
                }
            }
        }
        Ok(Some(out))
    }
}

/// The `created-by-v1` row naming `principal` as `id`'s creator, now.
pub(crate) fn created_by_row(id: ChangesetId, principal: &str) -> DerivedRow {
    let row = CreatedBy {
        principal: principal.to_string(),
        timestamp: unix_now(),
    };
    DerivedRow::new(CREATED_BY_KIND, id.0, Bytes::from(row.encode()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use leep_core::{FileChange, FileKind, Hash, RepoPath};

    use super::*;
    use crate::land_batch_tests::{gated_repo, queue_with_facts, release};
    use crate::review::AutoRule;
    use crate::tests::{commit as files_commit, repo};
    use crate::LandFacts;

    async fn commit(r: &Repo, parent: Option<ChangesetId>, n: u8) -> ChangesetId {
        let body = vec![n; 3];
        let content = r.put_blob(Bytes::from(body.clone())).await.unwrap();
        let mut changes = BTreeMap::new();
        changes.insert(
            RepoPath::new(format!("f{n}")).unwrap(),
            FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size: body.len() as u64,
            },
        );
        r.create_changeset(Changeset {
            parents: parent.into_iter().collect(),
            author: "t".into(),
            timestamp: i64::from(n),
            message: format!("change {n}\n\nbody"),
            changes,
            extra: BTreeMap::new(),
        })
        .await
        .unwrap()
    }

    fn ask(c: ChangesetId, by: &str, to: &[&str]) -> NewReviewRequest {
        NewReviewRequest {
            changeset: c,
            target_ref: "main".into(),
            requester: by.into(),
            reviewers: to.iter().map(|s| s.to_string()).collect(),
            message: String::new(),
            created: unix_now(),
        }
    }

    fn all_auto() -> ReviewRules {
        ReviewRules::new(
            [
                AutoRule::CommentOnly,
                AutoRule::WhitespaceOnly,
                AutoRule::DocsOnly,
            ],
            &["**/*.md".into()],
        )
        .unwrap()
    }

    fn docs() -> ReviewRules {
        ReviewRules::new([AutoRule::DocsOnly], &["**/*.md".into()]).unwrap()
    }

    /// A changeset with `files`, naming `from` in `leep.rebased_from`
    /// (newest first, as the CLI writes a resolved stack).
    async fn naming(
        r: &Repo,
        parent: ChangesetId,
        files: &[(&str, Option<&str>)],
        from: &[ChangesetId],
    ) -> ChangesetId {
        let id = files_commit(r, &[parent], files, "resolve").await;
        let mut cs = r.get_changeset(id).await.unwrap();
        let named: Vec<String> = from.iter().map(|c| c.to_string()).collect();
        cs.extra.insert(EXTRA_REBASED_FROM.into(), named.join(","));
        r.create_changeset(cs).await.unwrap()
    }

    async fn landed_by(r: &Repo, id: ChangesetId, actor: &str) -> ChangesetId {
        match r.land_as(id, "main", Some(actor)).await.unwrap() {
            leep_core::api::LandResponse::Landed { landed, .. } => landed,
            other => panic!("{other:?}"),
        }
    }

    async fn state(r: &Repo, q: &ReviewRequest) -> (ReviewRequestState, Option<ChangesetId>) {
        let q = r.review_request(q.id).await.unwrap();
        (q.state, q.landed_as)
    }

    /// Main with `a.rs` and a changelog; ada's X changes both and is
    /// requested; bo's change to the changelog lands first, so X conflicts.
    async fn conflicted(r: &Repo, x_files: &[(&str, Option<&str>)]) -> (ChangesetId, ChangesetId) {
        let base = files_commit(
            r,
            &[],
            &[("a.rs", Some("1\n")), ("CHANGELOG.md", Some("c\n"))],
            "base",
        )
        .await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let x = files_commit(r, &[base], x_files, "x").await;
        let m = files_commit(r, &[base], &[("CHANGELOG.md", Some("c\nm\n"))], "m").await;
        landed_by(r, m, "bo").await;
        (x, m)
    }

    /// The client resolves X's changelog conflict in a commit of its own
    /// that names X: the reviewed code is byte for byte X's, so the land
    /// closes the request by content, whoever ran it. Without the policy's
    /// docs rule the changelog counts as reviewed, and this resolution
    /// (neither the server's merge nor a union of the two lines) closes
    /// nothing.
    #[tokio::test]
    async fn a_client_resolution_naming_the_request_closes_it() {
        let r = repo();
        let (x, m) = conflicted(
            &r,
            &[("a.rs", Some("2\n")), ("CHANGELOG.md", Some("c\nx\n"))],
        )
        .await;
        let (q, _) = r
            .request_review(ask(x, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let z = naming(
            &r,
            m,
            &[("a.rs", Some("2\n")), ("CHANGELOG.md", Some("c\nm, x\n"))],
            &[x],
        )
        .await;
        assert_eq!(landed_by(&r, z, "cy").await, z);
        assert_eq!(
            r.close_landed_review_requests("main", z, z, Some("cy"), None)
                .await
                .unwrap(),
            0
        );
        assert_eq!(state(&r, &q).await, (ReviewRequestState::Open, None));
        assert_eq!(
            r.close_landed_review_requests("main", z, z, Some("cy"), Some(&docs()))
                .await
                .unwrap(),
            1
        );
        assert_eq!(state(&r, &q).await, (ReviewRequestState::Landed, Some(z)));
    }

    /// The client's resolution makes X's reviewed change to `a.rs` again on
    /// a base where `a.rs` moved: it is the server's own rebase of X's change
    /// there, and the changelog keeps both appended lines. That lands the
    /// reviewed change (ADR 0089), so the request closes, even with no auto
    /// rule. One extra line closes nothing, and neither does any merge on a
    /// ref whose lands never merge contents.
    #[tokio::test]
    async fn a_request_closes_when_its_change_lands_rebased_by_the_client() {
        for strict in [false, true] {
            let mut r = repo();
            if strict {
                r = r.with_land_conflicts(crate::LandConflicts::strict());
            }
            const A: &str = "top\n\nmid\n\nend\n";
            let base = files_commit(
                &r,
                &[],
                &[("a.rs", Some(A)), ("CHANGELOG.md", Some("c\n"))],
                "base",
            )
            .await;
            r.meta().cas_ref("main", None, Some(base)).await.unwrap();
            let x = files_commit(
                &r,
                &[base],
                &[
                    ("a.rs", Some("top\n\nmid\n\nend\nx\n")),
                    ("CHANGELOG.md", Some("c\nx\n")),
                ],
                "x",
            )
            .await;
            let m = files_commit(
                &r,
                &[base],
                &[
                    ("a.rs", Some("TOP\n\nmid\n\nend\n")),
                    ("CHANGELOG.md", Some("c\nm\n")),
                ],
                "m",
            )
            .await;
            landed_by(&r, m, "bo").await;
            let (q, _) = r
                .request_review(ask(x, "ada", &["rhea"]), None)
                .await
                .unwrap();
            let rules = ReviewRules::default();
            let evil = naming(
                &r,
                m,
                &[
                    ("a.rs", Some("TOP\n\nmid\n\nend\nx\nevil\n")),
                    ("CHANGELOG.md", Some("c\nm\nx\n")),
                ],
                &[x],
            )
            .await;
            assert!(!r
                .lands_reviewed_change(x, evil, &rules, &mut CarryScope::for_ref(true, None))
                .await
                .unwrap());
            let good = naming(
                &r,
                m,
                &[
                    ("a.rs", Some("TOP\n\nmid\n\nend\nx\n")),
                    ("CHANGELOG.md", Some("c\nm\nx\n")),
                ],
                &[x],
            )
            .await;
            assert!(r
                .lands_reviewed_change(x, good, &rules, &mut CarryScope::for_ref(true, None))
                .await
                .unwrap());
            assert!(!r
                .lands_reviewed_change(x, good, &rules, &mut CarryScope::for_ref(false, None))
                .await
                .unwrap());
            assert_eq!(landed_by(&r, good, "cy").await, good);
            assert_eq!(
                r.close_landed_review_requests("main", good, good, Some("cy"), None)
                    .await
                    .unwrap(),
                u64::from(!strict),
                "strict: {strict}"
            );
            let want = if strict {
                (ReviewRequestState::Open, None)
            } else {
                (ReviewRequestState::Landed, Some(good))
            };
            assert_eq!(state(&r, &q).await, want);
        }
    }

    /// ADR 0092: under the head's `carry identical`, a request for X closes
    /// by content exactly when X's verdict would carry to the resolution
    /// that landed: an identical change closes it, a rebased one does not,
    /// at land and at listing alike; under `carry merged` both close.
    #[tokio::test]
    async fn a_request_closes_exactly_when_its_verdict_carries_under_the_carry_line() {
        const A: &str = "top\n\nmid\n\nend\n";
        for (directive, via_listing) in [
            ("carry merged", false),
            ("carry merged", true),
            ("carry identical", false),
            ("carry identical", true),
        ] {
            let what = format!("{directive}, listing: {via_listing}");
            let r = repo();
            let owners_text = format!("rhea\n{directive}\n");
            let base = files_commit(
                &r,
                &[],
                &[
                    ("src/OWNERS", Some(owners_text.as_str())),
                    ("src/a.rs", Some(A)),
                    ("src/b.rs", Some("b\n")),
                    ("CHANGELOG.md", Some("c\n")),
                ],
                "base",
            )
            .await;
            r.meta().cas_ref("main", None, Some(base)).await.unwrap();
            // X changes both files; the head moved under `a.rs` only.
            let x = files_commit(
                &r,
                &[base],
                &[
                    ("src/a.rs", Some("top\n\nmid\n\nend\nx\n")),
                    ("src/b.rs", Some("bx\n")),
                ],
                "x",
            )
            .await;
            let m = files_commit(
                &r,
                &[base],
                &[("src/a.rs", Some("TOP\n\nmid\n\nend\n"))],
                "m",
            )
            .await;
            landed_by(&r, m, "bo").await;
            let (q, _) = r
                .request_review(ask(x, "ada", &["rhea"]), None)
                .await
                .unwrap();
            let good = naming(
                &r,
                m,
                &[
                    ("src/a.rs", Some("TOP\n\nmid\n\nend\nx\n")),
                    ("src/b.rs", Some("bx\n")),
                ],
                &[x],
            )
            .await;
            let rules = ReviewRules::default();
            let mut o = OwnersResolver::new(&r, Some(m)).await.unwrap();
            let carries = r
                .carry_check(
                    x,
                    good,
                    &rules,
                    &mut CarryScope::for_ref(true, Some(&mut o)),
                )
                .await
                .unwrap()
                .is_ok();
            assert_eq!(carries, directive == "carry merged", "{what}");
            // Landed by someone other than the requester: content only.
            if via_listing {
                r.meta().cas_ref("main", Some(m), Some(good)).await.unwrap();
                let open = ReviewRequestFilter {
                    states: vec![ReviewRequestState::Open],
                    limit: 10,
                    ..Default::default()
                };
                let listed = r.review_requests(&open, None).await.unwrap().0;
                assert_eq!(listed.is_empty(), carries, "{what}");
            } else {
                assert_eq!(landed_by(&r, good, "cy").await, good);
                assert_eq!(
                    r.close_landed_review_requests("main", good, good, Some("cy"), None)
                        .await
                        .unwrap(),
                    u64::from(carries),
                    "{what}"
                );
            }
            let want = if carries {
                (ReviewRequestState::Landed, Some(good))
            } else {
                (ReviewRequestState::Open, None)
            };
            assert_eq!(state(&r, &q).await, want, "{what}");
        }
        // An identical change still closes it under `carry identical`.
        let r = repo();
        let base = files_commit(
            &r,
            &[],
            &[
                ("OWNERS", Some("rhea\ncarry identical\n")),
                ("a.rs", Some(A)),
                ("b.rs", Some("b\n")),
            ],
            "base",
        )
        .await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let x = files_commit(&r, &[base], &[("a.rs", Some("x\n"))], "x").await;
        let m = files_commit(&r, &[base], &[("b.rs", Some("m\n"))], "m").await;
        landed_by(&r, m, "bo").await;
        let (q, _) = r
            .request_review(ask(x, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let same = naming(&r, m, &[("a.rs", Some("x\n"))], &[x]).await;
        assert_eq!(landed_by(&r, same, "cy").await, same);
        assert_eq!(
            r.close_landed_review_requests("main", same, same, Some("cy"), None)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            state(&r, &q).await,
            (ReviewRequestState::Landed, Some(same))
        );

        // The landed stack itself adds `carry identical` below the rebased
        // resolution: its land was judged under the head it moved from
        // (`carry merged`), so the request closes as the verdict carried.
        let r = repo();
        let base = files_commit(
            &r,
            &[],
            &[
                ("src/OWNERS", Some("rhea\ncarry merged\n")),
                ("src/a.rs", Some(A)),
            ],
            "base",
        )
        .await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let x = files_commit(
            &r,
            &[base],
            &[("src/a.rs", Some("top\n\nmid\n\nend\nx\n"))],
            "x",
        )
        .await;
        let m = files_commit(
            &r,
            &[base],
            &[("src/a.rs", Some("TOP\n\nmid\n\nend\n"))],
            "m",
        )
        .await;
        landed_by(&r, m, "bo").await;
        let (q, _) = r
            .request_review(ask(x, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let tighten = files_commit(
            &r,
            &[m],
            &[("src/OWNERS", Some("rhea\ncarry identical\n"))],
            "tighten",
        )
        .await;
        let good = naming(
            &r,
            tighten,
            &[("src/a.rs", Some("TOP\n\nmid\n\nend\nx\n"))],
            &[x],
        )
        .await;
        assert_eq!(landed_by(&r, good, "cy").await, good);
        assert_eq!(
            r.close_landed_review_requests("main", good, good, Some("cy"), None)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            state(&r, &q).await,
            (ReviewRequestState::Landed, Some(good))
        );
    }

    /// One changed byte in a reviewed file: the resolution is not the
    /// reviewed change, and only its requester's own land closes it.
    #[tokio::test]
    async fn a_resolution_that_changed_a_reviewed_byte_stays_open() {
        let r = repo();
        let (x, m) = conflicted(
            &r,
            &[("a.rs", Some("2\n")), ("CHANGELOG.md", Some("c\nx\n"))],
        )
        .await;
        let (q, _) = r
            .request_review(ask(x, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let z = naming(
            &r,
            m,
            &[("a.rs", Some("2!\n")), ("CHANGELOG.md", Some("c\nm\nx\n"))],
            &[x],
        )
        .await;
        landed_by(&r, z, "cy").await;
        assert_eq!(
            r.close_landed_review_requests("main", z, z, Some("cy"), Some(&all_auto()))
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            r.review_requests(&open_for("rhea"), Some(&all_auto()))
                .await
                .unwrap()
                .0
                .len(),
            1
        );
        assert_eq!(state(&r, &q).await, (ReviewRequestState::Open, None));
    }

    /// X changed only the changelog, which the docs rule approves: it
    /// closes once the changelog lands, in whatever docs form, under a
    /// changeset naming it. One that leaves the file alone does not.
    #[tokio::test]
    async fn an_auto_only_request_closes_when_its_docs_land_differently() {
        let r = repo();
        let (x, m) = conflicted(&r, &[("CHANGELOG.md", Some("c\nx\n"))]).await;
        let (q, _) = r
            .request_review(ask(x, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let elsewhere = naming(&r, m, &[("README.md", Some("r\n"))], &[x]).await;
        landed_by(&r, elsewhere, "cy").await;
        assert_eq!(
            r.close_landed_review_requests("main", elsewhere, elsewhere, Some("cy"), Some(&docs()))
                .await
                .unwrap(),
            0
        );
        let z = naming(&r, elsewhere, &[("CHANGELOG.md", Some("c\nm, x\n"))], &[x]).await;
        landed_by(&r, z, "cy").await;
        // Without the docs rule the changelog is reviewed content that
        // differs.
        assert_eq!(
            r.close_landed_review_requests("main", z, z, Some("cy"), None)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            r.close_landed_review_requests("main", z, z, Some("cy"), Some(&docs()))
                .await
                .unwrap(),
            1
        );
        assert_eq!(state(&r, &q).await, (ReviewRequestState::Landed, Some(z)));
    }

    /// A stack S1 then S2, both changing `a.rs`, resolved into one commit
    /// naming both: S2's reviewed old content is S1's, so the content rule
    /// refuses both.
    async fn resolved_stack(r: &Repo) -> (ReviewRequest, ReviewRequest, ChangesetId) {
        let (s1, m) = conflicted(
            r,
            &[("a.rs", Some("2\n")), ("CHANGELOG.md", Some("c\ns1\n"))],
        )
        .await;
        let s2 = files_commit(r, &[s1], &[("a.rs", Some("3\n"))], "s2").await;
        let (q1, _) = r
            .request_review(ask(s1, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let (q2, _) = r
            .request_review(ask(s2, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let z = naming(
            r,
            m,
            &[("a.rs", Some("3\n")), ("CHANGELOG.md", Some("c\nm\ns1\n"))],
            &[s2, s1],
        )
        .await;
        (q1, q2, z)
    }

    #[tokio::test]
    async fn the_requesters_own_land_closes_a_stack_entry_the_content_rule_refuses() {
        let r = repo();
        let (q1, q2, z) = resolved_stack(&r).await;
        assert!(!r
            .lands_reviewed_change(
                q2.changeset,
                z,
                &docs(),
                &mut CarryScope::for_ref(true, None)
            )
            .await
            .unwrap());
        landed_by(&r, z, "ada").await;
        assert_eq!(
            r.close_landed_review_requests("main", z, z, Some("ada"), Some(&docs()))
                .await
                .unwrap(),
            2
        );
        for q in [&q1, &q2] {
            assert_eq!(state(&r, q).await, (ReviewRequestState::Landed, Some(z)));
        }
    }

    /// The land's own move stands for its ref log entry: the requester rule
    /// holds for the requester's land and not for another agent's, as with
    /// the entry, and still once the entry is past the lookback.
    #[tokio::test]
    async fn a_lands_facts_stand_for_its_ref_log_entry() {
        for (actor, closes) in [("ada", 2), ("bo", 0)] {
            let r = repo();
            let (_, _, z) = resolved_stack(&r).await;
            let (answer, facts) = r.land_keyed_facts(z, "main", Some(actor), true, None).await;
            answer.unwrap();
            let entry = r.meta().ref_log(Some("main"), None, 1).await.unwrap();
            assert_eq!(facts.before, Some(entry[0].old));
            assert_eq!(entry[0].actor.as_deref(), Some(actor));
            let mut head = z;
            for n in 0..LAND_LOG_LOOKBACK + 2 {
                let (path, body) = (format!("n{n}.txt"), format!("{n}\n"));
                head =
                    files_commit(&r, &[head], &[(path.as_str(), Some(body.as_str()))], &path).await;
                r.land(head, "main").await.unwrap();
            }
            let close = |before| {
                let r = r.clone();
                async move {
                    let docs = docs();
                    r.close_landed_review_requests_with(
                        "main",
                        z,
                        z,
                        Some(actor),
                        Some(&docs),
                        before,
                    )
                    .await
                    .unwrap()
                }
            };
            assert_eq!(close(None).await, 0, "{actor}: log out of reach");
            assert_eq!(close(facts.before).await, closes, "{actor}");
        }
    }

    /// A repository whose ref log cannot be read, so what a close needs of
    /// a land's move comes from the land's facts or not at all.
    fn unlogged() -> Repo {
        let plan = leep_testkit::FaultPlan::new(1);
        plan.rate(&[leep_testkit::Op::RefLog], 1000, leep_testkit::Fault::Fail);
        Repo::new(
            std::sync::Arc::new(leep_core::memory::MemoryBlobStore::new()),
            std::sync::Arc::new(leep_testkit::FaultyMetaStore::new(
                std::sync::Arc::new(leep_core::memory::MemoryMetaStore::new()),
                plan,
            )),
        )
    }

    fn landed_of(resp: Result<leep_core::api::LandResponse>) -> ChangesetId {
        match resp.unwrap() {
            leep_core::api::LandResponse::Landed { landed, .. } => landed,
            other => panic!("{other:?}"),
        }
    }

    async fn land_facts(
        r: &Repo,
        cs: ChangesetId,
        actor: &str,
        id: Option<leep_core::LandId>,
    ) -> (ChangesetId, LandFacts) {
        let (resp, facts) = r.land_keyed_facts(cs, "main", Some(actor), true, id).await;
        (landed_of(resp), facts)
    }

    /// What `actor`'s land of `submitted` as `landed` closes, given `before`.
    async fn closes(
        r: &Repo,
        submitted: ChangesetId,
        landed: ChangesetId,
        actor: &str,
        before: Option<Option<ChangesetId>>,
    ) -> u64 {
        r.close_landed_review_requests_with(
            "main",
            submitted,
            landed,
            Some(actor),
            Some(&all_auto()),
            before,
        )
        .await
        .unwrap()
    }

    /// The base, on `main`; ada's request for a changeset on it that never
    /// lands; bo's changeset that names that one and has other content; and
    /// an unrelated one of ada's.
    async fn forged_beside(r: &Repo) -> (ChangesetId, ReviewRequest, ChangesetId, ChangesetId) {
        let base = commit(r, None, 1).await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let x = commit(r, Some(base), 2).await;
        let (q, _) = r
            .request_review(ask(x, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let forged = naming(r, base, &[("bo.rs", Some("bo\n"))], &[x]).await;
        let own = commit(r, Some(base), 3).await;
        (base, q, forged, own)
    }

    /// Two agents' lands in one batch: bo's names ada's request with a
    /// forged hint, ada's is beside it. Ada's land closes nothing by bo's
    /// change, as its move started above it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_batch_neighbours_forged_hint_closes_nothing() {
        let (r, gate) = gated_repo();
        let (base, q, forged, own) = forged_beside(&r).await;
        let lands = [(forged, Some("bo"), None), (own, Some("ada"), None)];
        let (blocker, tasks) = queue_with_facts(&r, &gate, base, &lands).await;
        release(&gate);
        blocker.await.unwrap().unwrap();
        let mut got = Vec::new();
        for t in tasks {
            let (resp, facts) = t.await.unwrap();
            got.push((landed_of(resp), facts.before));
        }
        let batches = r.land_queues.batches.lock().unwrap().clone();
        assert_eq!(batches, vec![vec![base], vec![forged, own]], "one batch");
        let [(bos, bo_before), (adas, ada_before)] = got[..] else {
            panic!("two lands")
        };
        // Each names the head its own move started from: with the log in
        // reach the closes below would come out the same without them.
        assert_eq!(bo_before, Some(Some(base)));
        assert_eq!(ada_before, Some(Some(bos)));
        assert_eq!(closes(&r, forged, bos, "bo", bo_before).await, 0);
        assert_eq!(closes(&r, own, adas, "ada", ada_before).await, 0);
        assert_eq!(state(&r, &q).await, (ReviewRequestState::Open, None));
        // The head the batch started from, taken for ada's own, would have
        // counted bo's change as hers.
        assert_eq!(closes(&r, own, adas, "ada", Some(Some(base))).await, 1);
    }

    /// One land id sent by two agents in one batch: only the first moved
    /// the ref, so ada, answered from bo's land, names no head and closes
    /// nothing by the hint bo's changeset carries.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_land_id_repeated_in_its_batch_is_not_the_second_senders_move() {
        let (r, gate) = gated_repo();
        let (base, q, forged, _) = forged_beside(&r).await;
        let id = leep_core::LandId::from_bytes(&[9; 16]).unwrap();
        let lands = [
            (forged, Some("bo"), Some(id.clone())),
            (forged, Some("ada"), Some(id)),
        ];
        let (blocker, tasks) = queue_with_facts(&r, &gate, base, &lands).await;
        release(&gate);
        blocker.await.unwrap().unwrap();
        let mut got = Vec::new();
        for t in tasks {
            let (resp, facts) = t.await.unwrap();
            got.push((landed_of(resp), facts.before));
        }
        let batches = r.land_queues.batches.lock().unwrap().clone();
        assert_eq!(batches, vec![vec![base], vec![forged, forged]], "one batch");
        assert_eq!(got, [(forged, Some(Some(base))), (forged, None)]);
        assert_eq!(closes(&r, forged, forged, "ada", None).await, 0);
        assert_eq!(state(&r, &q).await, (ReviewRequestState::Open, None));
        // Had the second land claimed the move, it would have closed it.
        assert_eq!(closes(&r, forged, forged, "ada", Some(Some(base))).await, 1);
    }

    /// A stack replayed onto a moved ref closes the requests for its
    /// members, as their copies, and the one its lower member names, by the
    /// requester rule; not the one named by bo's change it was replayed onto.
    #[tokio::test]
    async fn a_rebased_stack_closes_what_it_added_and_nothing_below() {
        let r = unlogged();
        let (base, below, forged, _) = forged_beside(&r).await;
        let x = commit(&r, Some(base), 4).await;
        let low = naming(&r, base, &[("low.rs", Some("low\n"))], &[x]).await;
        let top = files_commit(&r, &[low], &[("top.rs", Some("top\n"))], "top").await;
        let mut asked = Vec::new();
        for (cs, by) in [(x, "ada"), (low, "cy"), (top, "cy")] {
            let (q, _) = r
                .request_review(ask(cs, by, &["rhea"]), None)
                .await
                .unwrap();
            asked.push(q);
        }
        assert_eq!(land_facts(&r, forged, "bo", None).await.0, forged);
        let (top_copy, facts) = land_facts(&r, top, "ada", None).await;
        assert_ne!(top_copy, top);
        assert_eq!(facts.before, Some(Some(forged)));
        let low_copy = r.get_changeset(top_copy).await.unwrap().parents[0];
        assert_eq!(r.get_changeset(low_copy).await.unwrap().parents, [forged]);
        assert_eq!(closes(&r, top, top_copy, "ada", facts.before).await, 3);
        for (q, landed_as) in asked.iter().zip([low_copy, low_copy, top_copy]) {
            assert_eq!(
                state(&r, q).await,
                (ReviewRequestState::Landed, Some(landed_as))
            );
        }
        assert_eq!(state(&r, &below).await, (ReviewRequestState::Open, None));
    }

    /// A land that creates its ref added everything down to the root:
    /// `Some(None)` is a known head, not an unknown one.
    #[tokio::test]
    async fn a_land_that_creates_its_ref_closes_by_its_facts() {
        for (actor, want) in [("ada", 1), ("bo", 0)] {
            let r = unlogged();
            let base = commit(&r, None, 1).await;
            let x = commit(&r, Some(base), 2).await;
            // As on a protected ref, whose first change is reviewed too.
            let q = r
                .meta()
                .put_review_request(&ask(x, "ada", &["rhea"]))
                .await
                .unwrap();
            let low = naming(&r, base, &[("low.rs", Some("low\n"))], &[x]).await;
            let top = files_commit(&r, &[low], &[("top.rs", Some("top\n"))], "top").await;
            let (landed, facts) = land_facts(&r, top, actor, None).await;
            assert_eq!((landed, facts.before), (top, Some(None)));
            assert_eq!(closes(&r, top, top, actor, facts.before).await, want);
            let landed_as = (want == 1).then_some(low);
            assert_eq!(state(&r, &q).await.1, landed_as, "{actor}");
        }
    }

    #[tokio::test]
    async fn another_agents_land_naming_it_does_not() {
        let r = repo();
        let (q1, q2, z) = resolved_stack(&r).await;
        landed_by(&r, z, "bo").await;
        assert_eq!(
            r.close_landed_review_requests("main", z, z, Some("bo"), Some(&all_auto()))
                .await
                .unwrap(),
            0
        );
        // A listing has no actor: it closes by content only.
        assert_eq!(
            r.review_requests(&open_for("rhea"), Some(&all_auto()))
                .await
                .unwrap()
                .0
                .len(),
            2
        );
        for q in [&q1, &q2] {
            assert_eq!(state(&r, q).await, (ReviewRequestState::Open, None));
        }
    }

    /// A resolution put on the ref by a raw ref update, which no land path
    /// reports: a listing closes the request by the same content rule, with
    /// the policy's rules.
    #[tokio::test]
    async fn a_listing_closes_a_resolution_moved_by_a_raw_ref_update() {
        let r = repo();
        let (x, m) = conflicted(
            &r,
            &[("a.rs", Some("2\n")), ("CHANGELOG.md", Some("c\nx\n"))],
        )
        .await;
        let (q, _) = r
            .request_review(ask(x, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let z = naming(
            &r,
            m,
            &[("a.rs", Some("2\n")), ("CHANGELOG.md", Some("c\nm, x\n"))],
            &[x],
        )
        .await;
        // Something unrelated lands on top, so z is below the head.
        let top = files_commit(&r, &[z], &[("b.rs", Some("b\n"))], "top").await;
        r.meta().cas_ref("main", Some(m), Some(z)).await.unwrap();
        r.meta().cas_ref("main", Some(z), Some(top)).await.unwrap();
        assert_eq!(
            r.review_requests(&open_for("rhea"), None)
                .await
                .unwrap()
                .0
                .len(),
            1
        );
        assert!(r
            .review_requests(&open_for("rhea"), Some(&docs()))
            .await
            .unwrap()
            .0
            .is_empty());
        assert_eq!(state(&r, &q).await, (ReviewRequestState::Landed, Some(z)));
    }

    fn open_for(reviewer: &str) -> ReviewRequestFilter {
        ReviewRequestFilter {
            reviewer: Some(reviewer.into()),
            states: vec![ReviewRequestState::Open],
            limit: 50,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn created_by_is_written_once_with_the_changeset() {
        let r = repo();
        let base = commit(&r, None, 1).await;
        assert_eq!(r.created_by(base).await.unwrap(), None);
        let cs = r.get_changeset(base).await.unwrap();
        let next = Changeset {
            parents: vec![base],
            message: "by ada".into(),
            ..cs.clone()
        };
        let id = r
            .create_changeset_by(next.clone(), Some("ada"))
            .await
            .unwrap();
        let by = r.created_by(id).await.unwrap().unwrap();
        assert_eq!(by.principal, "ada");
        assert!(by.timestamp > 1_700_000_000);
        // A second create, by anyone, keeps the first creator.
        r.create_changeset_by(next, Some("bo")).await.unwrap();
        assert_eq!(r.created_by(id).await.unwrap().unwrap(), by);
        assert_eq!(r.info(id).await.unwrap().created_by, Some(by));
        // Without authentication nothing is recorded.
        let anon = Changeset {
            parents: vec![base],
            message: "anonymous".into(),
            ..cs
        };
        let id = r.create_changeset_by(anon, None).await.unwrap();
        assert_eq!(r.info(id).await.unwrap().created_by, None);
    }

    /// A changeset deleted with its rows but for `created-by-v1` (as a sweep
    /// from before ADR 0086 deletes it), then stored again: the write that
    /// inserts it records its own creator, replacing the row left behind.
    #[tokio::test]
    async fn a_row_left_by_a_deleted_changeset_is_replaced_by_the_next_creator() {
        let r = repo();
        let base = commit(&r, None, 1).await;
        let cs = r.get_changeset(base).await.unwrap();
        let x = Changeset {
            parents: vec![base],
            message: "x".into(),
            ..cs
        };
        let id = r.create_changeset_by(x.clone(), Some("ada")).await.unwrap();
        let old_kinds: Vec<&str> = crate::gc_unreachable::PER_CHANGESET_KINDS
            .iter()
            .copied()
            .filter(|k| *k != CREATED_BY_KIND)
            .collect();
        assert_eq!(
            r.meta().delete_changesets(&[id], &old_kinds).await.unwrap(),
            1
        );
        assert_eq!(
            r.created_by(id).await.unwrap().unwrap().principal,
            "ada",
            "the row was left behind"
        );
        // Another server stores it again.
        let other = Repo::new(r.blobs().clone(), r.meta().clone());
        assert_eq!(
            other
                .create_changeset_by(x.clone(), Some("bo"))
                .await
                .unwrap(),
            id
        );
        assert_eq!(other.created_by(id).await.unwrap().unwrap().principal, "bo");
        assert_eq!(
            other.info(id).await.unwrap().created_by.unwrap().principal,
            "bo"
        );
        // Stored, it is not written again by anyone.
        other.create_changeset_by(x, Some("cy")).await.unwrap();
        assert_eq!(other.created_by(id).await.unwrap().unwrap().principal, "bo");
    }

    #[tokio::test]
    async fn requests_are_listed_deduplicated_and_withdrawn() {
        let r = repo();
        let base = commit(&r, None, 1).await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let c = commit(&r, Some(base), 2).await;
        let (a, existing) = r
            .request_review(ask(c, "ada", &["rhea", "bo", "rhea"]), None)
            .await
            .unwrap();
        assert!(!existing);
        assert_eq!(a.reviewers, ["bo", "rhea"]);
        let (again, existing) = r
            .request_review(ask(c, "ada", &["bo", "rhea"]), None)
            .await
            .unwrap();
        assert!(existing);
        assert_eq!(again, a);
        let (other, existing) = r
            .request_review(ask(c, "ada", &["cy"]), None)
            .await
            .unwrap();
        assert!(!existing && other.id != a.id);
        assert_eq!(
            r.review_requests(&open_for("rhea"), None).await.unwrap().0,
            std::slice::from_ref(&a)
        );
        let entries = r.review_request_entries(vec![a.clone()]).await.unwrap();
        assert_eq!(entries[0].title.as_deref(), Some("change 2"));
        assert_eq!(entries[0].created_by, None);
        // Already on the ref, unknown, a bad ref: refused.
        assert!(r.request_review(ask(base, "ada", &[]), None).await.is_err());
        let ghost = ChangesetId(Hash::of_blob(b"ghost"));
        assert!(matches!(
            r.request_review(ask(ghost, "ada", &[]), None).await,
            Err(Error::NotFound(_))
        ));
        let mut bad = ask(c, "ada", &[]);
        bad.target_ref = "a..b".into();
        assert!(r.request_review(bad, None).await.is_err());
        // A ref that does not exist: nothing could ever close it.
        let mut nowhere = ask(c, "ada", &[]);
        nowhere.target_ref = "nowhere".into();
        assert!(matches!(
            r.request_review(nowhere, None).await,
            Err(Error::NotFound(_))
        ));

        let w = r.withdraw_review_request(a.id).await.unwrap();
        assert_eq!(w.state, ReviewRequestState::Withdrawn);
        assert!(r
            .review_requests(&open_for("rhea"), None)
            .await
            .unwrap()
            .0
            .is_empty());
        // Withdrawing again answers it as it is.
        assert_eq!(r.withdraw_review_request(a.id).await.unwrap(), w);
        assert!(matches!(
            r.withdraw_review_request(9999).await,
            Err(Error::NotFound(_))
        ));
    }

    /// The inbox lists every file the reviewer approves: the paths of the
    /// whole stack landing the request would add, not only the tip's; once
    /// the stack is on the target, the tip's own.
    #[tokio::test]
    async fn an_entry_lists_the_files_of_the_whole_stack() {
        let r = repo();
        let base = files_commit(&r, &[], &[("a", Some("0\n"))], "base").await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let c1 = files_commit(&r, &[base], &[("b", Some("b\n"))], "c1").await;
        let c2 = files_commit(&r, &[c1], &[("a", Some("1\n"))], "c2").await;
        let (q, _) = r.request_review(ask(c2, "ada", &[]), None).await.unwrap();
        let e = r.review_request_entries(vec![q.clone()]).await.unwrap();
        let paths: Vec<&str> = e[0].paths.iter().map(|p| p.as_str()).collect();
        assert_eq!((paths, e[0].changed), (vec!["a", "b"], 2));

        // c1 landed: only c2 is left to approve.
        r.meta()
            .cas_ref("main", Some(base), Some(c1))
            .await
            .unwrap();
        let e = r.review_request_entries(vec![q]).await.unwrap();
        let paths: Vec<&str> = e[0].paths.iter().map(|p| p.as_str()).collect();
        assert_eq!((paths, e[0].changed), (vec!["a"], 1));
    }

    /// Asking again about a descendant on the same ref closes the older
    /// request as superseded, stored as a withdrawal naming the newer
    /// changeset; other refs, other requesters and unrelated work stay open.
    #[tokio::test]
    async fn a_newer_request_on_the_work_supersedes_the_older() {
        let r = repo();
        let base = commit(&r, None, 1).await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        r.meta().cas_ref("other", None, Some(base)).await.unwrap();
        let c1 = commit(&r, Some(base), 2).await;
        let side = commit(&r, Some(base), 4).await;
        // Asked a minute before ada made c2 on top of c1.
        let early = |mut q: NewReviewRequest| {
            q.created = unix_now() - 60;
            q
        };
        let (old, _) = r
            .request_review(early(ask(c1, "ada", &["rhea"])), None)
            .await
            .unwrap();
        let c2 = {
            let id = commit(&r, Some(c1), 3).await;
            let mut cs = r.get_changeset(id).await.unwrap();
            cs.message.push_str(" by ada");
            r.create_changeset_by(cs, Some("ada")).await.unwrap()
        };
        let (unrelated, _) = r
            .request_review(early(ask(side, "ada", &["rhea"])), None)
            .await
            .unwrap();
        let (bos, _) = r
            .request_review(early(ask(c1, "bo", &["rhea"])), None)
            .await
            .unwrap();
        // Asks dan, whom the newer request does not ask: kept.
        let (dans, _) = r
            .request_review(early(ask(c1, "ada", &["dan"])), None)
            .await
            .unwrap();
        // Asked after c2 was made: a stack entry, not replaced by c2.
        let (stack, _) = r
            .request_review(ask(c1, "ada", &["cy"]), None)
            .await
            .unwrap();
        let mut elsewhere = early(ask(c1, "ada", &["rhea"]));
        elsewhere.target_ref = "other".into();
        let (elsewhere, _) = r.request_review(elsewhere, None).await.unwrap();
        let mut rx = r.review_requests_changed();
        rx.borrow_and_update();
        let (new, existing) = r
            .request_review(ask(c2, "ada", &["rhea"]), None)
            .await
            .unwrap();
        assert!(!existing);
        assert!(rx.has_changed().unwrap(), "waiters are woken");
        let old = r.review_request(old.id).await.unwrap();
        assert_eq!(old.state, ReviewRequestState::Withdrawn);
        assert_eq!(old.landed_as, Some(c2));
        for q in [&unrelated, &bos, &dans, &stack, &elsewhere, &new] {
            assert_eq!(state(&r, q).await.0, ReviewRequestState::Open, "{q:?}");
        }
        let e = r.review_request_entries(vec![old]).await.unwrap().remove(0);
        assert_eq!(
            e.closed_reason,
            Some(leep_core::api::CloseReason::Superseded)
        );
        assert_eq!(e.superseded_by, Some(c2));
        assert_eq!(e.request.landed_as, None, "not a land on the wire");
        let open: Vec<u64> = r
            .review_requests(&open_for("rhea"), None)
            .await
            .unwrap()
            .0
            .iter()
            .map(|q| q.id)
            .collect();
        assert_eq!(open, [new.id, elsewhere.id, bos.id, unrelated.id]);
        // c2 has no creator row in a store without one: supersedes nothing.
        let c3 = commit(&r, Some(c2), 5).await;
        r.request_review(ask(c3, "ada", &["rhea"]), None)
            .await
            .unwrap();
        assert_eq!(state(&r, &new).await.0, ReviewRequestState::Open);
    }

    /// An open request past the expiry is closed as expired when listed or
    /// read, and leaves the inbox; a landed one is left alone, and `None`
    /// never expires.
    #[tokio::test]
    async fn requests_past_the_expiry_close_as_expired() {
        let r = repo().with_review_request_expiry(Some(60));
        let base = commit(&r, None, 1).await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let c = commit(&r, Some(base), 2).await;
        let d = commit(&r, Some(base), 3).await;
        let mut stale = ask(c, "ada", &["rhea"]);
        stale.created = unix_now() - 61;
        let (stale, _) = r.request_review(stale, None).await.unwrap();
        let (fresh, _) = r
            .request_review(ask(d, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let listed = r.review_requests(&open_for("rhea"), None).await.unwrap().0;
        assert_eq!(listed, std::slice::from_ref(&fresh));
        let q = r.review_request(stale.id).await.unwrap();
        assert_eq!(
            (q.state, q.landed_as),
            (ReviewRequestState::Withdrawn, Some(c))
        );
        let e = r.review_request_entries(vec![q]).await.unwrap().remove(0);
        assert_eq!(e.closed_reason, Some(leep_core::api::CloseReason::Expired));
        assert_eq!((e.superseded_by, e.request.landed_as), (None, None));

        // Read directly: closed on the read too.
        let mut old = ask(d, "bo", &["rhea"]);
        old.created = unix_now() - 3600;
        let (old, _) = r.request_review(old, None).await.unwrap();
        assert_eq!(state(&r, &old).await.0, ReviewRequestState::Withdrawn);

        let never = repo().with_review_request_expiry(None);
        assert_eq!(never.review_request_expiry(), None);
        assert_eq!(
            repo().review_request_expiry(),
            Some(leep_core::review_request::DEFAULT_REQUEST_EXPIRY_SECS)
        );
    }

    /// One requester's open requests are capped; withdrawing one, or one
    /// landing, makes room.
    #[tokio::test]
    async fn open_requests_per_requester_are_capped() {
        let r = repo();
        let base = commit(&r, None, 1).await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let c = commit(&r, Some(base), 2).await;
        let mut first = None;
        for i in 0..MAX_OPEN_REQUESTS {
            let name = format!("r{i}");
            let (q, existing) = r
                .request_review(ask(c, "ada", &[&name]), None)
                .await
                .unwrap();
            assert!(!existing);
            first.get_or_insert(q.id);
        }
        let err = r
            .request_review(ask(c, "ada", &["one-more"]), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains(TOO_MANY_REQUESTS_MARKER), "{err}");
        // An existing one is still answered, and others may still ask.
        assert!(
            r.request_review(ask(c, "ada", &["r0"]), None)
                .await
                .unwrap()
                .1
        );
        r.request_review(ask(c, "bo", &["one-more"]), None)
            .await
            .unwrap();
        r.withdraw_review_request(first.unwrap()).await.unwrap();
        r.request_review(ask(c, "ada", &["one-more"]), None)
            .await
            .unwrap();
        // Requests whose change reached the ref by a raw move stop counting.
        let err = r
            .request_review(ask(c, "ada", &["two-more"]), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains(TOO_MANY_REQUESTS_MARKER), "{err}");
        r.meta().cas_ref("main", Some(base), Some(c)).await.unwrap();
        let d = commit(&r, Some(c), 3).await;
        r.request_review(ask(d, "ada", &["two-more"]), None)
            .await
            .unwrap();
    }

    /// `leep.rebased_from` is client data: a changeset that names another
    /// agent's unlanded changeset in it, landed and then built on by a
    /// replayed land, must not close that agent's request.
    #[tokio::test]
    async fn a_forged_rebased_from_closes_nothing() {
        let r = repo();
        let base = commit(&r, None, 1).await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let x = commit(&r, Some(base), 2).await;
        let (qa, _) = r
            .request_review(ask(x, "ada", &["rhea"]), None)
            .await
            .unwrap();
        // Bo's changeset claims to be a copy of ada's and lands.
        let mut forged = r
            .get_changeset(commit(&r, Some(base), 3).await)
            .await
            .unwrap();
        forged.message = "not a copy".into();
        forged.extra.insert(
            leep_core::changeset::EXTRA_REBASED_FROM.into(),
            x.to_string(),
        );
        let y = r.create_changeset(forged).await.unwrap();
        r.land_as(y, "main", Some("bo")).await.unwrap();
        // Bo's own land of it closes nothing, whatever the auto rules.
        assert_eq!(
            r.close_landed_review_requests("main", y, y, Some("bo"), Some(&all_auto()))
                .await
                .unwrap(),
            0
        );
        // Cy's land is replayed on top of it.
        let w = commit(&r, Some(base), 4).await;
        let landed = match r.land_as(w, "main", Some("cy")).await.unwrap() {
            leep_core::api::LandResponse::Landed {
                landed, rebased, ..
            } => {
                assert!(rebased);
                landed
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(r.get_changeset(landed).await.unwrap().parents, [y]);
        assert_eq!(
            r.close_landed_review_requests("main", w, landed, None, None)
                .await
                .unwrap(),
            0
        );
        // Ada's own land on top: the requester rule counts only what her
        // land added, not bo's forged changeset below it.
        let v = commit(&r, Some(landed), 5).await;
        r.land_as(v, "main", Some("ada")).await.unwrap();
        assert_eq!(
            r.close_landed_review_requests("main", v, v, Some("ada"), None)
                .await
                .unwrap(),
            0
        );
        // Nor does a listing, which walks past the forged changeset.
        assert_eq!(
            r.review_requests(&open_for("rhea"), Some(&all_auto()))
                .await
                .unwrap()
                .0
                .len(),
            1
        );
        let qa = r.review_request(qa.id).await.unwrap();
        assert_eq!((qa.state, qa.landed_as), (ReviewRequestState::Open, None));
    }

    /// A land that moves nothing (a re-land of what is already on the ref,
    /// a replayed land id) writes no ref log entry. Its requester must not
    /// close their request through another agent's forged-hint land: not by
    /// that agent's older entry, nor by the no-entry fallback.
    #[tokio::test]
    async fn a_re_land_by_the_requester_closes_nothing_by_hint() {
        let r = repo();
        let base = commit(&r, None, 1).await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let x = commit(&r, Some(base), 2).await;
        let (qa, _) = r
            .request_review(ask(x, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let m = commit(&r, Some(base), 3).await;
        r.land_as(m, "main", Some("bo")).await.unwrap();
        // Bo's forged hint, replayed into a server copy that names it.
        let mut forged = r
            .get_changeset(commit(&r, Some(base), 4).await)
            .await
            .unwrap();
        forged
            .extra
            .insert(EXTRA_REBASED_FROM.into(), x.to_string());
        let y = r.create_changeset(forged).await.unwrap();
        let id = leep_core::store::LandId::from_bytes(&[7; 16]).unwrap();
        let (copy, facts) = land_facts(&r, y, "bo", Some(id.clone())).await;
        assert_eq!(facts.before, Some(Some(m)));
        assert_ne!(copy, y);
        assert!(r.carry_candidates(copy).await.unwrap().contains(&x));
        // Ada's land of `cs`, answered with the copy, and what it closes
        // given its own facts: it moved nothing, so they name no head.
        let ada_lands = |cs, id| {
            let r = r.clone();
            async move {
                let (landed, facts) = land_facts(&r, cs, "ada", id).await;
                assert_eq!((landed, facts.before), (copy, None));
                closes(&r, cs, copy, "ada", facts.before).await
            }
        };
        // Ada re-lands the copy (already the head) and the original (already
        // landed as the copy), and replays bo's land id: bo's entry is the
        // newest naming the copy, so nothing is hers.
        assert_eq!(ada_lands(copy, None).await, 0);
        assert_eq!(ada_lands(y, None).await, 0);
        assert_eq!(ada_lands(y, Some(id)).await, 0);
        // With the entry out of reach, the fallback checks the copy by
        // content only.
        let a = commit(&r, Some(copy), 5).await;
        let b = commit(&r, Some(a), 6).await;
        r.meta().cas_ref("main", Some(copy), Some(a)).await.unwrap();
        for i in 0..LAND_LOG_LOOKBACK {
            let (from, to) = if i % 2 == 0 { (a, b) } else { (b, a) };
            r.meta()
                .cas_ref("main", Some(from), Some(to))
                .await
                .unwrap();
        }
        assert_eq!(ada_lands(copy, None).await, 0);
        assert_eq!(
            r.review_request(qa.id).await.unwrap().state,
            ReviewRequestState::Open
        );
    }

    /// Of concurrent creates of one changeset by different tokens exactly
    /// one records itself, and a later create of a stored changeset never
    /// does, even when no creator was recorded.
    #[tokio::test]
    async fn only_the_insert_records_a_creator() {
        let r = repo();
        let base = commit(&r, None, 1).await;
        let cs = r.get_changeset(base).await.unwrap();
        let old = r
            .create_changeset_by(cs.clone(), Some("mallory"))
            .await
            .unwrap();
        assert_eq!(r.created_by(old).await.unwrap(), None);
        let next = Changeset {
            parents: vec![base],
            message: "raced".into(),
            ..cs
        };
        let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
        let made = futures_util::future::join_all(
            names
                .iter()
                .map(|n| r.create_changeset_by(next.clone(), Some(n))),
        )
        .await;
        let id = made[0].as_ref().unwrap();
        assert!(made.iter().all(|m| m.as_ref().unwrap() == id));
        let by = r.created_by(*id).await.unwrap().unwrap();
        assert!(names.contains(&by.principal.as_str()));
        r.create_changeset_by(next, Some("mallory")).await.unwrap();
        assert_eq!(r.created_by(*id).await.unwrap(), Some(by));
    }

    /// A land closes the request of what it landed, of the stack below
    /// it (by the copies it replayed) and of anything now on the ref,
    /// and leaves other requests open.
    #[tokio::test]
    async fn landing_closes_requests_of_the_stack_and_its_copies() {
        let r = repo();
        let base = commit(&r, None, 1).await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let s1 = commit(&r, Some(base), 2).await;
        let s2 = commit(&r, Some(s1), 3).await;
        let elsewhere = commit(&r, Some(base), 4).await;
        // Someone else lands first, so the stack is replayed.
        let moved = commit(&r, Some(base), 5).await;
        r.land(moved, "main").await.unwrap();
        let (q1, _) = r
            .request_review(ask(s1, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let (q2, _) = r
            .request_review(ask(s2, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let (q3, _) = r
            .request_review(ask(elsewhere, "bo", &["rhea"]), None)
            .await
            .unwrap();
        r.meta().cas_ref("dev", None, Some(base)).await.unwrap();
        let mut dev = ask(s2, "ada", &["rhea"]);
        dev.target_ref = "dev".into();
        let (q4, _) = r.request_review(dev, None).await.unwrap();
        let landed = match r.land(s2, "main").await.unwrap() {
            leep_core::api::LandResponse::Landed {
                landed, rebased, ..
            } => {
                assert!(rebased);
                landed
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(
            r.close_landed_review_requests("main", s2, landed, None, None)
                .await
                .unwrap(),
            2
        );
        let q2 = r.review_request(q2.id).await.unwrap();
        assert_eq!(
            (q2.state, q2.landed_as),
            (ReviewRequestState::Landed, Some(landed))
        );
        let q1 = r.review_request(q1.id).await.unwrap();
        let copy_of_s1 = r.get_changeset(landed).await.unwrap().parents[0];
        assert_eq!(
            (q1.state, q1.landed_as),
            (ReviewRequestState::Landed, Some(copy_of_s1))
        );
        for q in [q3.id, q4.id] {
            assert_eq!(
                r.review_request(q).await.unwrap().state,
                ReviewRequestState::Open
            );
        }
        // Closing again closes nothing.
        assert_eq!(
            r.close_landed_review_requests("main", s2, landed, None, None)
                .await
                .unwrap(),
            0
        );

        // A move the land path never reported: listing notices.
        let ff = commit(&r, Some(landed), 6).await;
        let (q5, _) = r
            .request_review(ask(ff, "bo", &["rhea"]), None)
            .await
            .unwrap();
        r.meta()
            .cas_ref("main", Some(landed), Some(ff))
            .await
            .unwrap();
        let open: Vec<u64> = r
            .review_requests(&open_for("rhea"), None)
            .await
            .unwrap()
            .0
            .iter()
            .map(|q| q.id)
            .collect();
        assert_eq!(open, [q4.id, q3.id]);
        let q5 = r.review_request(q5.id).await.unwrap();
        assert_eq!(
            (q5.state, q5.landed_as),
            (ReviewRequestState::Landed, Some(ff))
        );
    }

    /// The squash of `tip` on `parent`, with its checked row when
    /// `checked`, landed on main by `actor` and followed by the close a
    /// land runs. Answers what landed.
    async fn squash_land(
        r: &Repo,
        parent: ChangesetId,
        tip: ChangesetId,
        checked: bool,
        actor: &str,
    ) -> ChangesetId {
        let cs = crate::squash_skip_tests::squash_cs(r, parent, tip, "squash").await;
        let s = if checked {
            let (s, row) = r.create_squash(cs, tip, None).await.unwrap();
            assert!(row.is_some());
            s
        } else {
            r.create_changeset(cs).await.unwrap()
        };
        let landed = landed_by(r, s, actor).await;
        r.close_landed_review_requests("main", s, landed, Some(actor), None)
            .await
            .unwrap();
        landed
    }

    /// A checked squash closes what landing its tip as a stack would: the
    /// tip and its first-parent chain down to the squash's parent, a merge
    /// of main and a change followed by fixes to the same file included,
    /// whoever asked and whatever the reviewers said. A changeset that came
    /// in through a merge's other parent stays open, as a stack land leaves
    /// it.
    #[tokio::test]
    async fn a_squash_closes_what_landing_its_stack_would() {
        let r = repo();
        let base = files_commit(&r, &[], &[("a.rs", Some("1\n"))], "base").await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let x0 = files_commit(&r, &[base], &[("a.rs", Some("2\n"))], "x0").await;
        let x1 = files_commit(&r, &[x0], &[("a.rs", Some("3\n"))], "fix").await;
        let m = files_commit(&r, &[base], &[("m.txt", Some("m\n"))], "m").await;
        landed_by(&r, m, "bo").await;
        let merged = files_commit(&r, &[x1, m], &[("m.txt", Some("m\n"))], "merge main").await;
        let y = files_commit(&r, &[base], &[("y.txt", Some("y\n"))], "y").await;
        let tip = files_commit(&r, &[merged, y], &[("y.txt", Some("y\n"))], "merge y").await;
        let (q0, _) = r
            .request_review(ask(x0, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let (qm, _) = r
            .request_review(ask(merged, "eve", &["rhea"]), None)
            .await
            .unwrap();
        let (qy, _) = r
            .request_review(ask(y, "ian", &["rhea"]), None)
            .await
            .unwrap();
        let landed = squash_land(&r, m, tip, true, "cy").await;
        for q in [&q0, &qm] {
            assert_eq!(
                state(&r, q).await,
                (ReviewRequestState::Landed, Some(landed)),
                "{}",
                q.changeset
            );
        }
        assert_eq!(state(&r, &qy).await, (ReviewRequestState::Open, None));
    }

    /// A squash whose claim the server did not check closes nothing of the
    /// branch, even its tip's own change, landed byte for byte.
    #[tokio::test]
    async fn an_unchecked_squash_closes_nothing_of_its_branch() {
        let r = repo();
        let base = files_commit(&r, &[], &[("a.rs", Some("1\n"))], "base").await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let x = files_commit(&r, &[base], &[("a.rs", Some("2\n"))], "x").await;
        let (q, _) = r
            .request_review(ask(x, "ada", &["rhea"]), None)
            .await
            .unwrap();
        squash_land(&r, base, x, false, "ada").await;
        assert_eq!(state(&r, &q).await, (ReviewRequestState::Open, None));
    }

    /// B is stacked on A: squashing B lands A's changeset too, so its
    /// request closes; another branch's request does not.
    #[tokio::test]
    async fn a_squash_of_a_stacked_branch_closes_the_lower_branchs_request() {
        let r = repo();
        let base = files_commit(&r, &[], &[("a.rs", Some("1\n"))], "base").await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let a = files_commit(&r, &[base], &[("a.rs", Some("2\n"))], "a").await;
        let b = files_commit(&r, &[a], &[("b.rs", Some("b\n"))], "b").await;
        let c = files_commit(&r, &[base], &[("c.rs", Some("c\n"))], "c").await;
        let (qa, _) = r
            .request_review(ask(a, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let (qc, _) = r
            .request_review(ask(c, "ian", &["rhea"]), None)
            .await
            .unwrap();
        let landed = squash_land(&r, base, b, true, "cy").await;
        assert_eq!(
            state(&r, &qa).await,
            (ReviewRequestState::Landed, Some(landed))
        );
        assert_eq!(state(&r, &qc).await, (ReviewRequestState::Open, None));
    }

    /// When main moved, the land lands a server copy of the squash. A copy
    /// that lands the squash's reviewed change stands for it, so the stack
    /// closes: one onto an unrelated change, and one whose file was merged
    /// with main's change, which ADR 0089's rebase rule still counts as the
    /// squash's change.
    #[tokio::test]
    async fn a_rebased_squash_closes_by_its_stack() {
        let r = repo();
        let lines = |first: &str, last: &str| format!("{first}\n2\n3\n4\n5\n6\n{last}\n");
        let base = files_commit(
            &r,
            &[],
            &[("a.rs", Some(&lines("1", "7"))), ("b.rs", Some("1\n"))],
            "base",
        )
        .await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let x0 = files_commit(&r, &[base], &[("a.rs", Some(&lines("x", "7")))], "x0").await;
        let x1 = files_commit(&r, &[x0], &[("b.rs", Some("2\n"))], "x1").await;
        let (q0, _) = r
            .request_review(ask(x0, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let (q1, _) = r
            .request_review(ask(x1, "eve", &["rhea"]), None)
            .await
            .unwrap();

        // Main moved elsewhere: the copy lands the squash's change.
        let other = files_commit(&r, &[base], &[("o.txt", Some("o\n"))], "o").await;
        landed_by(&r, other, "bo").await;
        let landed = squash_land(&r, base, x1, true, "cy").await;
        assert_ne!(r.get_changeset(landed).await.unwrap().parents, vec![base]);
        for q in [&q0, &q1] {
            assert_eq!(
                state(&r, q).await,
                (ReviewRequestState::Landed, Some(landed))
            );
        }

        // Main changed a.rs too: the copy's a.rs is a merge of both, which
        // is still the server's rebase of the squash's change (ADR 0089),
        // so the stack closes as well.
        let r = repo();
        let base = files_commit(
            &r,
            &[],
            &[("a.rs", Some(&lines("1", "7"))), ("b.rs", Some("1\n"))],
            "base",
        )
        .await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let x0 = files_commit(&r, &[base], &[("a.rs", Some(&lines("x", "7")))], "x0").await;
        let x1 = files_commit(&r, &[x0], &[("b.rs", Some("2\n"))], "x1").await;
        let (q0, _) = r
            .request_review(ask(x0, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let other = files_commit(&r, &[base], &[("a.rs", Some(&lines("1", "m")))], "o").await;
        landed_by(&r, other, "bo").await;
        let landed = squash_land(&r, base, x1, true, "cy").await;
        assert_eq!(
            crate::tests::text(&r, landed, "a.rs").await.as_deref(),
            Some(lines("x", "m").as_str())
        );
        assert_eq!(
            state(&r, &q0).await,
            (ReviewRequestState::Landed, Some(landed))
        );
    }

    /// Past 64 changesets a squash is not taken as its stack: its newest 64
    /// are compared by content alone, and the older ones stay open.
    #[tokio::test]
    async fn past_the_bound_a_squash_closes_by_content_only() {
        let r = repo();
        let base = files_commit(&r, &[], &[("a.rs", Some("1\n"))], "base").await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let mut chain = vec![base];
        for i in 0..SQUASH_CANDIDATE_LIMIT + 1 {
            let path = format!("f{i}.rs");
            let body = format!("{i}\n");
            let prev = *chain.last().unwrap();
            chain.push(files_commit(&r, &[prev], &[(&path, Some(&body))], "step").await);
        }
        let tip = *chain.last().unwrap();
        let fixed = files_commit(&r, &[tip], &[("a.rs", Some("2\n"))], "a").await;
        let top = files_commit(&r, &[fixed], &[("a.rs", Some("3\n"))], "fix").await;
        let (q_old, _) = r
            .request_review(ask(chain[1], "ada", &["rhea"]), None)
            .await
            .unwrap();
        let (q_new, _) = r
            .request_review(ask(tip, "eve", &["rhea"]), None)
            .await
            .unwrap();
        let (q_fixed, _) = r
            .request_review(ask(fixed, "ian", &["rhea"]), None)
            .await
            .unwrap();
        let landed = squash_land(&r, base, top, true, "cy").await;
        assert_eq!(
            state(&r, &q_new).await,
            (ReviewRequestState::Landed, Some(landed))
        );
        assert_eq!(state(&r, &q_old).await, (ReviewRequestState::Open, None));
        assert_eq!(state(&r, &q_fixed).await, (ReviewRequestState::Open, None));
    }

    /// Under `carry identical` (ADR 0092) a copy whose file was merged with
    /// main's change is not the squash's change, so it is not taken as the
    /// stack: the changesets the row holds go to the content rule alone,
    /// and only the one whose file landed as reviewed closes.
    #[tokio::test]
    async fn a_copy_that_is_not_the_squash_closes_by_content_only() {
        let r = repo();
        let lines = |first: &str, last: &str| format!("{first}\n2\n3\n4\n5\n6\n{last}\n");
        let base = files_commit(
            &r,
            &[],
            &[
                ("OWNERS", Some("carry identical\n")),
                ("a.rs", Some(&lines("1", "7"))),
                ("b.rs", Some("1\n")),
            ],
            "base",
        )
        .await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        let x0 = files_commit(&r, &[base], &[("a.rs", Some(&lines("x", "7")))], "x0").await;
        let x1 = files_commit(&r, &[x0], &[("b.rs", Some("2\n"))], "x1").await;
        let (q0, _) = r
            .request_review(ask(x0, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let (q1, _) = r
            .request_review(ask(x1, "eve", &["rhea"]), None)
            .await
            .unwrap();
        let other = files_commit(&r, &[base], &[("a.rs", Some(&lines("1", "m")))], "o").await;
        landed_by(&r, other, "bo").await;
        let landed = squash_land(&r, base, x1, true, "cy").await;
        assert_eq!(
            crate::tests::text(&r, landed, "a.rs").await.as_deref(),
            Some(lines("x", "m").as_str())
        );
        assert_eq!(state(&r, &q0).await, (ReviewRequestState::Open, None));
        assert_eq!(
            state(&r, &q1).await,
            (ReviewRequestState::Landed, Some(landed))
        );
    }

    /// A squash whose tip was swept costs only that squash: in the same
    /// land, a request that the server copy of a changeset below it closes
    /// still closes.
    #[tokio::test]
    async fn a_squash_that_cannot_be_read_costs_only_itself() {
        let r = repo();
        let base = files_commit(&r, &[], &[("a.rs", Some("1\n"))], "base").await;
        r.meta().cas_ref("main", None, Some(base)).await.unwrap();
        // X, requested, then a branch on X squashed onto X.
        let x = files_commit(&r, &[base], &[("x.rs", Some("x\n"))], "x").await;
        let t = files_commit(&r, &[x], &[("t.rs", Some("t\n"))], "t").await;
        let (qx, _) = r
            .request_review(ask(x, "ada", &["rhea"]), None)
            .await
            .unwrap();
        let (qt, _) = r
            .request_review(ask(t, "eve", &["rhea"]), None)
            .await
            .unwrap();
        let cs = crate::squash_skip_tests::squash_cs(&r, x, t, "squash").await;
        let (s, _) = r.create_squash(cs, t, None).await.unwrap();
        // Main moved: the land adds a copy of X and a copy of the squash.
        let o = files_commit(&r, &[base], &[("o.rs", Some("o\n"))], "o").await;
        landed_by(&r, o, "bo").await;
        let landed = landed_by(&r, s, "cy").await;
        assert_ne!(landed, s);
        let x_copy = r.get_changeset(landed).await.unwrap().parents[0];
        assert_eq!(r.rebased_origin(x_copy).await.unwrap(), Some(x));
        // The branch was deleted and its tip swept before the close ran.
        r.meta().delete_changesets(&[t], &[]).await.unwrap();
        r.close_landed_review_requests("main", s, landed, Some("cy"), None)
            .await
            .unwrap();
        assert_eq!(
            state(&r, &qx).await,
            (ReviewRequestState::Landed, Some(x_copy))
        );
        assert_eq!(state(&r, &qt).await, (ReviewRequestState::Open, None));
    }
}

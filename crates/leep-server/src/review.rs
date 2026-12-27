//! The review service: policy file, reviewer lookup and the `--require-review`
//! land policy (ADR 0011).
//!
//! Reviews are keyed by (changeset, reviewer name) and the store has no prefix
//! listing, so a changeset's reviews are found with one lookup per principal:
//! the write-role tokens from the tokens file. Reviewers are therefore bound
//! to the token names the server was started with.
//!
//! The policy file is read at startup and again on SIGHUP (ADR 0024), and is
//! strict like the others:
//!
//! ```json
//! { "refs": ["main"],
//!   "auto_approve": ["comment_only", "whitespace_only", "docs_only"],
//!   "docs_globs": ["**/*.md", "docs/**"],
//!   "identical_only_globs": ["**/Cargo.lock"] }
//! ```
//!
//! `identical_only_globs` (ADR 0092) name paths whose verdicts carry only to
//! identical changes, never to a rebase or union (ADR 0089).
//!
//! `"lineage": { "siblings": true }` (ADR 0113) also refuses a verdict from
//! an identity whose parent spawned the changeset's creator; the creator
//! itself, its ancestors and its descendants are always refused.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use leep_core::api::{
    NotCounted, OriginReview, OriginStatus, PathReview, ReviewEntry, ReviewStatusResponse,
    ReviewsResponse,
};
use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::review::{DelegatedReviewer, Review, ReviewSource, Verdict, NEEDS_REVIEW_MARKER};
use leep_core::review_index::{Complete, Posted};
use leep_core::{ChangesetId, Error, RepoPath, Result};
use leep_derive::owners::{BadOwnersLine, OwnersResolver};
use leep_derive::review::{
    AutoRule, Carried, CarryRefusal, CarryScope, ChangesetReview, PathRule, ReviewRules,
    MAX_CARRY_CANDIDATES,
};
use leep_derive::{LandPolicy, Repo};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    #[serde(default)]
    refs: Vec<String>,
    #[serde(default)]
    auto_approve: Vec<String>,
    #[serde(default)]
    docs_globs: Vec<String>,
    #[serde(default)]
    identical_only_globs: Vec<String>,
    #[serde(default)]
    lineage: LineageFile,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct LineageFile {
    #[serde(default)]
    siblings: bool,
}

/// Most candidates with reviews one judgement compares (ADR 0085).
pub const MAX_CARRY_CHECKS: usize = 16;

/// Most origins a rejection or withdrawal takes approvals back from. Far
/// past what a land reads, since an approval left on one stays live, but
/// bounded: a client writes the origins, and each costs two reads.
pub const MAX_TAKE_BACK_ORIGINS: usize = 1024;

/// Most set-aside approvals a land refusal names; the rest are counted.
/// Each is a clause of one error line, and a stack can name many origins.
pub const MAX_NOT_COUNTED_NAMED: usize = 8;

/// Most changesets a squash may hold for their reviews to approve it, each
/// judged as a land would; the squash of a longer branch is reviewed itself.
pub const MAX_SQUASH_JUDGED: usize = 64;

/// What a judgement found about each origin, for a status or a refusal.
#[derive(Default)]
struct Origins {
    list: Vec<OriginStatus>,
    /// For an origin with approvals set aside: the paths its check carries
    /// on, so a refusal names it only beside a path it would have approved.
    covers: HashMap<ChangesetId, HashSet<RepoPath>>,
}

/// More origins than one judgement reads. One left out could hold a
/// rejection, so nothing carries and a land is refused (ADR 0085).
#[derive(Clone, Copy)]
enum TooManyOrigins {
    Named,
    Reviewed,
}

impl TooManyOrigins {
    fn text(self, id: ChangesetId, target_ref: &str) -> String {
        let (limit, what) = match self {
            TooManyOrigins::Named => (MAX_CARRY_CANDIDATES, "origins"),
            TooManyOrigins::Reviewed => (MAX_CARRY_CHECKS, "origins that others reviewed"),
        };
        format!(
            "changeset {id} names more than {limit} {what} (`{EXTRA_REBASED_FROM}`, and theirs \
             in turn), the most a land reads, so a rejection of one could be missed; land the \
             change as a new changeset, which names none (from its branch, `leep land --squash \
             --ref {target_ref}`), and have that one reviewed as it stands"
        )
    }
}

/// What one review decision (a status request, a listing or a land check)
/// reads once and then keeps.
#[derive(Default)]
pub struct CarryCache {
    /// The review index's marker (ADR 0128), once read; `None` inside: the
    /// store has none, so each reviewer is looked up.
    complete: Option<Option<Arc<Complete>>>,
    /// Every live delegated reviewer, whose number has no limit. Read only
    /// for a changeset that the index cannot answer for.
    delegated: Option<Vec<String>>,
    /// Whether the verdicts of a delegated reviewer found by the index count.
    counts: HashMap<String, bool>,
    /// The reviews of each carry candidate.
    reviews: HashMap<ChangesetId, Vec<Review>>,
    /// Reviewers with a review row that is stored and cannot be read.
    unreadable: HashSet<String>,
}

/// The comment of a review whose stored row cannot be read (it does not
/// decode, or names another reviewer). It stands as a rejection, newer than
/// any other word of its reviewer, until they give a verdict again, which
/// rewrites the row: taking it for no review could let a rejection through.
/// Only ever in memory, never stored.
pub const UNREADABLE_COMMENT: &str =
    "this review cannot be read (its stored row is damaged); it counts as a rejection until \
     its reviewer gives a verdict again";

/// The timestamp of such a review: later than any other, so that among a
/// reviewer's words on several origins it is the one that decides.
const UNREADABLE_AT: i64 = i64::MAX;

/// `reviewer`'s review of a changeset whose row cannot be read.
fn unreadable_review(reviewer: String) -> Review {
    Review {
        reviewer,
        verdict: Verdict::Reject,
        comment: UNREADABLE_COMMENT.to_string(),
        timestamp: UNREADABLE_AT,
    }
}

/// Whether `r` stands for a review row that cannot be read.
pub fn is_unreadable(r: &Review) -> bool {
    r.timestamp == UNREADABLE_AT && r.comment == UNREADABLE_COMMENT
}

/// `r` as a listing shows it: a review that cannot be read has no time.
pub fn listed(mut r: Review) -> Review {
    if is_unreadable(&r) {
        r.timestamp = 0;
    }
    r
}

/// The parsed policy file: the refs that require review and the auto rules.
pub struct ReviewPolicy {
    pub refs: Vec<String>,
    pub rules: ReviewRules,
    /// The rule names and globs as written, so a reload can tell whether the
    /// rules changed (`ReviewRules` is opaque).
    pub auto_approve: Vec<String>,
    pub docs_globs: Vec<String>,
    pub identical_only_globs: Vec<String>,
    /// Whether siblings of a changeset's creator are refused too.
    pub lineage_siblings: bool,
}

impl ReviewPolicy {
    pub fn parse(text: &str) -> std::result::Result<ReviewPolicy, String> {
        let file: PolicyFile = serde_json::from_str(text).map_err(|e| format!("bad JSON: {e}"))?;
        if file.refs.iter().any(|r| r.trim().is_empty()) {
            return Err("empty ref name in refs".into());
        }
        let mut auto = Vec::new();
        for name in &file.auto_approve {
            auto.push(AutoRule::parse(name).ok_or_else(|| {
                let valid: Vec<_> = AutoRule::ALL.iter().map(|r| r.name()).collect();
                format!(
                    "unknown auto_approve rule {name:?} (expected one of {})",
                    valid.join(", ")
                )
            })?);
        }
        let rules = ReviewRules::new(auto, &file.docs_globs)
            .and_then(|r| r.with_identical_only(&file.identical_only_globs))
            .map_err(|e| {
                e.to_string()
                    .trim_start_matches("invalid input: ")
                    .to_string()
            })?;
        Ok(ReviewPolicy {
            refs: file.refs,
            rules,
            auto_approve: file.auto_approve,
            docs_globs: file.docs_globs,
            identical_only_globs: file.identical_only_globs,
            lineage_siblings: file.lineage.siblings,
        })
    }

    pub fn from_file(path: &Path) -> std::result::Result<ReviewPolicy, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read review policy file {}: {e}", path.display()))?;
        ReviewPolicy::parse(&text)
            .map_err(|e| format!("review policy file {}: {e}", path.display()))
    }
}

/// Reads and judges reviews for the endpoints and the land policy.
pub struct ReviewService {
    rules: ReviewRules,
    reviewers: Vec<String>,
    lineage_siblings: bool,
    /// Tokens-file entries whose delegated descendants with the `review`
    /// grant also review (ADR 0112), with when each expires.
    roots: Vec<(String, Option<i64>)>,
    /// The signed tokens the operator revoked (ADR 0117): names, which
    /// revoke their subtrees, and `jti:<id>`s.
    revoked: Vec<String>,
}

impl ReviewService {
    /// `reviewers` are the principals whose reviews count (see `Auth::reviewers`).
    pub fn new(reviewers: Vec<String>, rules: ReviewRules) -> Self {
        ReviewService {
            rules,
            reviewers,
            lineage_siblings: false,
            roots: Vec::new(),
            revoked: Vec::new(),
        }
    }

    /// Also refuse verdicts from siblings of a changeset's creator.
    pub fn with_lineage_siblings(mut self, on: bool) -> Self {
        self.lineage_siblings = on;
        self
    }

    /// Whether siblings of a changeset's creator are refused too.
    pub fn lineage_siblings(&self) -> bool {
        self.lineage_siblings
    }

    /// Let live delegated identities with the `review` grant below `roots`
    /// review too (ADR 0112; see `Auth::review_roots`).
    pub fn with_delegated_roots(mut self, roots: Vec<(String, Option<i64>)>) -> Self {
        self.roots = roots;
        self
    }

    /// The signed-token revocations to honour (`Auth::signed_revoked`):
    /// a revoked delegated reviewer's verdicts stop counting at once.
    pub fn with_revoked(mut self, revoked: Vec<String>) -> Self {
        self.revoked = revoked;
        self
    }

    fn live_root(&self, name: &str, now: i64) -> bool {
        let root = name.split('/').next().unwrap_or_default();
        name.contains('/')
            && self
                .roots
                .iter()
                .any(|(n, exp)| n == root && exp.is_none_or(|e| now < e))
    }

    /// `ids` are the token's own id and those above it.
    fn revoked(&self, name: &str, ids: &[&str]) -> bool {
        self.revoked.iter().any(|r| match r.strip_prefix("jti:") {
            Some(j) => ids.contains(&j),
            None => name == r || leep_core::agent::is_descendant(name, r),
        })
    }

    /// The delegated identities that posted a review here with the `review`
    /// grant (ADR 0119's roster), while the token they reviewed with is live
    /// and unrevoked and their root may still write, review and spawn. Read
    /// once for every decision, so a revocation or an expiry counts from the
    /// next one.
    async fn delegated(&self, repo: &Repo) -> Result<Vec<String>> {
        if self.roots.is_empty() {
            return Ok(Vec::new());
        }
        let now = leep_core::store::unix_now();
        let rows = repo.delegated_reviewers(now).await?;
        self.counting(repo, rows, now).await
    }

    /// The names among the live roster rows `rows` whose verdicts count.
    async fn counting(
        &self,
        repo: &Repo,
        mut rows: Vec<DelegatedReviewer>,
        now: i64,
    ) -> Result<Vec<String>> {
        rows.retain(|r| self.live_root(&r.name, now));
        // Only an id in the list makes what is above a token matter.
        let above = if self.revoked.iter().any(|r| r.starts_with("jti:")) {
            let jtis: Vec<&str> = rows.iter().map(|r| r.jti.as_str()).collect();
            repo.delegated_ancestors(&jtis).await?
        } else {
            Default::default()
        };
        rows.retain(|r| {
            let mut ids = vec![r.jti.as_str()];
            ids.extend(above.get(&r.jti).into_iter().flatten().map(String::as_str));
            !self.revoked(&r.name, &ids)
        });
        Ok(rows.into_iter().map(|r| r.name).collect())
    }

    /// Whether `name` may be asked to review now: a tokens-file reviewer,
    /// or a delegated identity under a root that may review and spawn that
    /// the operator has not revoked. Signed identities are stored nowhere,
    /// so whether it holds the `review` grant is known only when it posts a
    /// verdict, which is refused without it.
    pub async fn may_review(&self, _repo: &Repo, name: &str) -> Result<bool> {
        if self.reviewers.iter().any(|r| r == name) {
            return Ok(true);
        }
        let now = leep_core::store::unix_now();
        Ok(self.live_root(name, now)
            && name
                .split('/')
                .skip(1)
                .all(|seg| leep_core::agent::check_segment(seg).is_ok())
            && !self.revoked(name, &[]))
    }

    /// The policy's auto rules, for closing review requests by content.
    pub fn rules(&self) -> &ReviewRules {
        &self.rules
    }

    /// The principals whose reviews count.
    pub fn reviewers(&self) -> &[String] {
        &self.reviewers
    }

    /// Stored reviews of exactly `id`, sorted by reviewer.
    async fn reviews_for(
        &self,
        repo: &Repo,
        id: ChangesetId,
        seen: &mut CarryCache,
    ) -> Result<Vec<Review>> {
        let mut found = self.reviews_of(repo, &[id], seen).await?;
        Ok(found.remove(&id).unwrap_or_default())
    }

    /// The stored reviews of each of `ids` that count, sorted by reviewer;
    /// ids with none are left out. A row of a reviewer that counts which
    /// does not decode or names another reviewer stands as a rejection
    /// ([`UNREADABLE_COMMENT`]), never as no review. Where the index is complete it
    /// names who reviewed (ADR 0128); otherwise every possible reviewer is
    /// looked up, with the same answer.
    pub async fn reviews_of(
        &self,
        repo: &Repo,
        ids: &[ChangesetId],
        seen: &mut CarryCache,
    ) -> Result<HashMap<ChangesetId, Vec<Review>>> {
        let complete = self.index_marker(repo, seen).await?;
        let mut named = match &complete {
            Some(complete) => repo.indexed_reviewers(complete, ids).await?,
            None => HashMap::new(),
        };
        let (found, unread): (Vec<ChangesetId>, Vec<ChangesetId>) =
            ids.iter().partition(|id| named.contains_key(*id));
        // A row whose body names another reviewer than its key is among the
        // marker's orphans under that other name, which hashes to another
        // key, so the index names nobody for it. Find whose key it is among
        // the names a decision looks up without the index: that reviewer's
        // row is then read, and counts as one that cannot be read.
        if let Some(complete) = complete.filter(|c| !c.orphans.is_empty()) {
            let keys: HashSet<leep_core::Hash> =
                complete.orphans.iter().map(|o| o.review_key).collect();
            if seen.delegated.is_none() {
                seen.delegated = Some(self.delegated(repo).await?);
            }
            let all = self.reviewers.iter().chain(seen.delegated.iter().flatten());
            let all: Vec<&String> = all.collect();
            for id in &found {
                for name in &all {
                    if keys.contains(&leep_core::review::review_key(*id, name)) {
                        if let Some(names) = named.get_mut(id) {
                            names.insert((*name).clone());
                        }
                    }
                }
            }
        }
        self.note_counting(repo, named.values().flatten(), seen)
            .await?;
        let mut pairs: Vec<(ChangesetId, &str)> = Vec::new();
        for id in found {
            pairs.extend(
                named[&id]
                    .iter()
                    .filter(|n| seen.counts.get(*n) == Some(&true))
                    .map(|n| (id, n.as_str())),
            );
        }
        let (mut out, mut bad) = repo.reviews_at_noting(&pairs).await?;
        if !unread.is_empty() {
            if seen.delegated.is_none() {
                seen.delegated = Some(self.delegated(repo).await?);
            }
            let mut all = self.reviewers.clone();
            all.extend(seen.delegated.iter().flatten().cloned());
            let (more, more_bad) = repo.reviews_by_noting(&unread, &all).await?;
            out.extend(more);
            bad.extend(more_bad);
        }
        for (id, name) in bad {
            seen.unreadable.insert(name.clone());
            out.entry(id).or_default().push(unreadable_review(name));
        }
        for reviews in out.values_mut() {
            reviews.sort_by(|a, b| a.reviewer.cmp(&b.reviewer));
        }
        Ok(out)
    }

    /// The index's marker as the decision first read it. Never kept for the
    /// next decision: an undo or a restore may have removed it.
    async fn index_marker(
        &self,
        repo: &Repo,
        seen: &mut CarryCache,
    ) -> Result<Option<Arc<Complete>>> {
        if let Some(c) = &seen.complete {
            return Ok(c.clone());
        }
        let c = repo.review_index_complete().await?.map(Arc::new);
        seen.complete = Some(c.clone());
        Ok(c)
    }

    /// Find out whether the verdicts of each of `names` count, for those
    /// `seen` does not know yet, by the rows of those names alone.
    async fn note_counting(
        &self,
        repo: &Repo,
        names: impl Iterator<Item = &String>,
        seen: &mut CarryCache,
    ) -> Result<()> {
        let now = leep_core::store::unix_now();
        let mut ask = Vec::new();
        for name in names {
            if seen.counts.contains_key(name) {
                continue;
            }
            let listed = self.reviewers.contains(name);
            seen.counts.insert(name.clone(), listed);
            if !listed && self.live_root(name, now) {
                ask.push(name.as_str());
            }
        }
        let rows = repo.delegated_reviewers_named(&ask, now).await?;
        for name in self.counting(repo, rows, now).await? {
            seen.counts.insert(name, true);
        }
        Ok(())
    }

    /// [`Self::reviews_for`] with each review's `review-source-v1` row, when
    /// there is one.
    async fn entries_for(
        &self,
        repo: &Repo,
        id: ChangesetId,
        seen: &mut CarryCache,
    ) -> Result<Vec<ReviewEntry>> {
        let mut out = Vec::new();
        for review in self.reviews_for(repo, id, seen).await? {
            let row = repo.get_review_source(id, &review.reviewer).await?;
            out.push(ReviewEntry {
                source: row
                    .as_ref()
                    .map(|s| s.source.clone())
                    .filter(|s| !s.is_empty()),
                via: row.map(|s| s.via),
                review: listed(review),
                carried_from: None,
            });
        }
        Ok(out)
    }

    /// The `GET .../reviews` answer: `id`'s own reviews, then those that
    /// carry to it (ADR 0085) with `carried_from` naming the changeset
    /// reviewed, one per reviewer and candidate, as the judge reads them.
    /// A changeset with neither but recorded as a server-made rebase of one
    /// that has some reports those, with `via` naming the original: they do
    /// not count, since the copy does not reproduce their change.
    ///
    /// With more origins than a judgement reads ([`TooManyOrigins`]) only
    /// `id`'s own reviews are listed, and nothing says so: this answers what
    /// was said, never whether `id` is approved. `status` gives the refusal.
    pub async fn describe(&self, repo: &Repo, id: ChangesetId) -> Result<ReviewsResponse> {
        let mut seen = CarryCache::default();
        let mut own = self.entries_for(repo, id, &mut seen).await?;
        let mine: Vec<Review> = own.iter().map(|e| e.review.clone()).collect();
        // A listing names no ref: judge as the server's default lands do,
        // with the policy's identical-only globs but no ref's `OWNERS`.
        let carried = self
            .carried(
                repo,
                id,
                &mine,
                &mut CarryScope::for_ref(repo.carry_merges(""), None),
                &mut seen,
                None,
            )
            .await?;
        for c in carried.unwrap_or_default() {
            for review in c.reviews {
                // An approval the lineage rule does not count here comes back
                // as a withdrawal (`carried`); it was not one, so leave it out.
                let given = seen.reviews.get(&c.from).and_then(|rs| {
                    rs.iter()
                        .find(|r| r.reviewer == review.reviewer)
                        .map(|r| r.verdict)
                });
                if review.verdict == Verdict::Withdrawn && given == Some(Verdict::Approve) {
                    continue;
                }
                let row = repo.get_review_source(c.from, &review.reviewer).await?;
                own.push(ReviewEntry {
                    source: row
                        .as_ref()
                        .map(|s| s.source.clone())
                        .filter(|s| !s.is_empty()),
                    via: row.map(|s| s.via),
                    review: listed(review),
                    carried_from: Some(c.from),
                });
            }
        }
        if !own.is_empty() {
            return Ok(ReviewsResponse {
                reviews: own,
                via: None,
            });
        }
        // Reviews of the originals of a server-made copy, listed as not
        // counting. No set-aside approval shows here: a copy's creator is
        // its original's, and the lineage could not post one on that.
        for origin in repo.rebase_chain(id).await? {
            let found = self.entries_for(repo, origin, &mut seen).await?;
            if !found.is_empty() {
                return Ok(ReviewsResponse {
                    reviews: found,
                    via: Some(origin),
                });
            }
        }
        Ok(ReviewsResponse {
            reviews: Vec::new(),
            via: None,
        })
    }

    /// Judge `id` for a land on `target_ref` with its own reviews and those
    /// carried from the changesets it names as its origins whose reviewed
    /// changes it reproduces (ADR 0085, 0089). `seen` keeps the roster and
    /// each candidate's reviews for the rest of the request or land check;
    /// `origins`, when given, gets what was found about each candidate. With
    /// more origins than it reads, the second answer is why a land is
    /// refused, and the first counts `id`'s own reviews alone.
    async fn judge(
        &self,
        repo: &Repo,
        id: ChangesetId,
        target_ref: &str,
        owners: &mut OwnersResolver<'_>,
        seen: &mut CarryCache,
        origins: Option<&mut Origins>,
    ) -> Result<(ChangesetReview, Option<String>)> {
        let reviews = self.reviews_for(repo, id, seen).await?;
        let mut scope = CarryScope::for_ref(repo.carry_merges(target_ref), Some(&mut *owners));
        let carried = self
            .carried(repo, id, &reviews, &mut scope, seen, origins)
            .await?;
        let (carried, refused) = match carried {
            Ok(c) => (c, None),
            Err(many) => (Vec::new(), Some(many.text(id, target_ref))),
        };
        let review = repo
            .review_changeset_carried(id, &self.rules, &reviews, &carried, owners)
            .await?;
        Ok((review, refused))
    }

    /// The tip whose reviews approve `id` as its squash (ADR 0129,
    /// amendment of 2026-12-20): `leep land --squash` lands a reviewed
    /// branch as one new changeset, which no reviewer has seen. It counts as
    /// approved on `target_ref` when [`Repo::squash_stack`] shows it changes
    /// exactly what the branch's changesets change together, and each of
    /// those would pass this land policy itself, judged by [`Self::judge`]
    /// against the same head's owners: what landing the branch as it is
    /// would need. A rejected path of `id`, any reject or withdrawal on `id`
    /// itself, a bad `OWNERS` line in any of them and more than
    /// [`MAX_SQUASH_JUDGED`] of them each stop it.
    async fn squash_judged(
        &self,
        repo: &Repo,
        id: ChangesetId,
        target_ref: &str,
        review: &ChangesetReview,
        owners: &mut OwnersResolver<'_>,
        seen: &mut CarryCache,
    ) -> Result<Option<ChangesetId>> {
        if review.paths.iter().any(|p| p.rule == PathRule::Rejected) {
            return Ok(None);
        }
        let own = self.reviews_for(repo, id, seen).await?;
        if own.iter().any(|r| r.verdict != Verdict::Approve) {
            return Ok(None);
        }
        let Some((tip, held)) = repo.squash_stack(id, MAX_SQUASH_JUDGED).await? else {
            return Ok(None);
        };
        for m in held {
            if bad_owners_text(repo, m).await?.is_some() {
                return Ok(None);
            }
            let (review, unread) = self.judge(repo, m, target_ref, owners, seen, None).await?;
            if unread.is_some() || !review.approved() {
                return Ok(None);
            }
        }
        Ok(Some(tip))
    }

    /// The verdicts `id` takes from candidate origins. A reviewer with any
    /// review of `id` itself, a withdrawal included, has said what they
    /// think of `id`, so only reviewers without one carry, and an approval
    /// from the lineage of `id`'s creator is set aside (ADR 0085 rule 4).
    /// Withdrawals on a candidate are kept: each reviewer's newest review
    /// among the candidates that reproduce a path decides it. Each candidate
    /// counts on its own, so a resolved stack carries every entry whose
    /// reviewed changes it kept exactly.
    ///
    /// At most [`MAX_CARRY_CANDIDATES`] candidates are read, and at most
    /// [`MAX_CARRY_CHECKS`] with reviews compared. With one more the answer is
    /// [`TooManyOrigins`]: stopping early could drop a newer reject that a
    /// later candidate holds. `scope` says where a path
    /// may carry as the server's rebase or a union of insertions (ADR 0089,
    /// 0092).
    /// `origins`, when given, gets each compared candidate with its
    /// verdicts and why it did not carry.
    async fn carried(
        &self,
        repo: &Repo,
        id: ChangesetId,
        own: &[Review],
        scope: &mut CarryScope<'_, '_>,
        seen: &mut CarryCache,
        mut origins: Option<&mut Origins>,
    ) -> Result<std::result::Result<Vec<Carried>, TooManyOrigins>> {
        let (candidates, more) = repo.carry_walk(id).await?;
        if more {
            return Ok(Err(TooManyOrigins::Named));
        }
        let mut out = Vec::new();
        let mine: HashSet<&str> = own.iter().map(|r| r.reviewer.as_str()).collect();
        // `id`'s creator, read for the first carried approval (see below).
        let mut creator: Option<Option<String>> = None;
        let mut checks = 0;
        // With the index the candidates' reviews are read together. Looking
        // each reviewer up costs more than the loop often needs, so that
        // goes one candidate at a time.
        if self.index_marker(repo, seen).await?.is_some() {
            let new: Vec<_> = candidates
                .iter()
                .filter(|c| !seen.reviews.contains_key(c))
                .copied()
                .collect();
            let mut found = self.reviews_of(repo, &new, seen).await?;
            for from in new {
                let reviews = found.remove(&from).unwrap_or_default();
                seen.reviews.insert(from, reviews);
            }
        }
        for from in candidates {
            let reviews: Vec<Review> = match seen.reviews.get(&from) {
                Some(r) => r.clone(),
                None => {
                    let r = self.reviews_for(repo, from, seen).await?;
                    seen.reviews.insert(from, r.clone());
                    r
                }
            };
            let reviews: Vec<Review> = reviews
                .into_iter()
                .filter(|r| !mine.contains(r.reviewer.as_str()))
                .collect();
            if reviews.is_empty() {
                continue;
            }
            checks += 1;
            if checks > MAX_CARRY_CHECKS {
                if let Some(o) = origins {
                    for s in o.list.iter_mut() {
                        s.carried = false;
                        s.differs.clear();
                        s.reason = Some(format!(
                            "more than {MAX_CARRY_CHECKS} reviewed origins; none carry"
                        ));
                    }
                }
                return Ok(Err(TooManyOrigins::Reviewed));
            }
            let check = repo.carry_check(from, id, &self.rules, scope).await?;
            // An approval is judged as if it were posted on `id` (ADR 0085,
            // 0113): one from the lineage of `id`'s creator becomes a
            // withdrawal, so that reviewer has no verdict on `id`. It stays
            // in place with its time, so each reviewer's newest review is
            // chosen first and an older rejection they replaced with it does
            // not come back. Rejections carry whoever gave them: a rebase must
            // not be a way to remove one.
            let mut reviews = reviews;
            let mut not_counted = Vec::new();
            // Only where the check carries: elsewhere nothing of this origin
            // counts, and its status gives that reason with its reviews.
            let judged = matches!(&check, Ok(p) if !p.is_empty());
            for r in reviews
                .iter_mut()
                .filter(|r| judged && r.verdict == Verdict::Approve)
            {
                if creator.is_none() {
                    creator = Some(
                        repo.created_by_through_rebases(id)
                            .await?
                            .map(|c| c.principal),
                    );
                }
                let Some(author) = creator.as_ref().and_then(|c| c.as_deref()) else {
                    break;
                };
                if let Some(why) =
                    crate::review_lineage::refusal_text(&r.reviewer, author, self.lineage_siblings)
                {
                    r.verdict = Verdict::Withdrawn;
                    not_counted.push((r.reviewer.clone(), why));
                }
            }
            if let Some(o) = origins.as_deref_mut() {
                let (carried, differs, reason) = match &check {
                    Ok(paths) if !paths.is_empty() => (true, Vec::new(), None),
                    Ok(_) => (
                        false,
                        Vec::new(),
                        Some("every path of it is approved by an auto rule".to_string()),
                    ),
                    Err(CarryRefusal::Differs(p)) => (false, vec![p.clone()], None),
                    Err(why @ CarryRefusal::IdenticalOnly { path, .. }) => {
                        (false, vec![path.clone()], Some(why.to_string()))
                    }
                    Err(why) => (false, Vec::new(), Some(why.to_string())),
                };
                // Approvals that do not count here are not listed; when
                // nothing else is, the rule is the reason.
                let (carried, reason) = if carried && not_counted.len() == reviews.len() {
                    let why: Vec<String> = not_counted
                        .iter()
                        .map(|(who, why)| format!("approval by {who} does not count here: {why}"))
                        .collect();
                    (false, Some(why.join("; ")))
                } else {
                    (carried, reason)
                };
                if let (Ok(paths), false) = (&check, not_counted.is_empty()) {
                    o.covers.insert(from, paths.keys().cloned().collect());
                }
                o.list.push(OriginStatus {
                    from,
                    reviews: reviews
                        .iter()
                        .filter(|r| !not_counted.iter().any(|(who, _)| *who == r.reviewer))
                        .map(|r| OriginReview {
                            reviewer: r.reviewer.clone(),
                            verdict: r.verdict,
                        })
                        .collect(),
                    carried,
                    differs,
                    reason,
                    not_counted: not_counted
                        .iter()
                        .map(|(who, why)| NotCounted {
                            reviewer: who.clone(),
                            reason: why.clone(),
                        })
                        .collect(),
                });
            }
            // An empty set reproduces nothing a verdict could count on.
            match check {
                Ok(paths) if !paths.is_empty() => out.push(Carried {
                    from,
                    paths,
                    reviews,
                }),
                _ => {}
            }
        }
        Ok(Ok(out))
    }

    /// The origins a verdict on `id` may take approvals back from: none for
    /// an approval, else all of them, past the 64 a land reads. Asked before
    /// the verdict is stored: with more than [`MAX_TAKE_BACK_ORIGINS`] the
    /// verdict is refused, since it could leave an approval live unsaid.
    /// Nothing is lost by that: `id` names too many origins to land where
    /// review is required, so no verdict on it decides anything.
    pub async fn take_back_origins(
        &self,
        repo: &Repo,
        id: ChangesetId,
        verdict: Verdict,
    ) -> Result<Vec<ChangesetId>> {
        if verdict == Verdict::Approve {
            return Ok(Vec::new());
        }
        let (origins, more) = repo.carry_walk_to(id, MAX_TAKE_BACK_ORIGINS).await?;
        if more {
            return Err(Error::Policy(format!(
                "changeset {id} names more than {MAX_TAKE_BACK_ORIGINS} origins \
                 (`{EXTRA_REBASED_FROM}`, and theirs in turn), so an approval of yours on one \
                 of them could be missed; it cannot land where review is required, so give the \
                 verdict on the changesets you approved instead"
            )));
        }
        Ok(origins)
    }

    /// After `reviewer` rejects or withdraws on `id`, the same verdict on
    /// each candidate whose approval by them would carry to `id`. Otherwise
    /// a later copy naming only that candidate would carry the approval the
    /// reviewer just took back on an identical change. Returns the
    /// candidates written.
    ///
    /// The verdict being posted is the reviewer's newest word whatever the
    /// clocks say, so an approval stamped later (skewed servers, a clock
    /// stepped back) is still taken back, and the row written is stamped no
    /// earlier than it so the judge never ranks it below. `origins` is what
    /// [`Self::take_back_origins`] found.
    pub async fn take_back(
        &self,
        repo: &Repo,
        id: ChangesetId,
        origins: &[ChangesetId],
        review: &Review,
        via: &str,
        posted: Posted,
    ) -> Result<Vec<ChangesetId>> {
        let mut theirs = repo
            .reviews_by(origins, std::slice::from_ref(&review.reviewer))
            .await?;
        let mut written = Vec::new();
        for &from in origins {
            let Some(theirs) = theirs.remove(&from).and_then(|mut r| r.pop()) else {
                continue;
            };
            if theirs.verdict != Verdict::Approve {
                continue;
            }
            // With merges whatever the ref or its files declare: taking
            // back more than any ref would carry is the safe side.
            if !repo
                .carried_paths(from, id, &self.rules, &mut CarryScope::widest())
                .await?
                .is_some_and(|p| !p.is_empty())
            {
                continue;
            }
            let timestamp = if theirs.timestamp >= review.timestamp {
                theirs.timestamp.saturating_add(1)
            } else {
                review.timestamp
            };
            repo.put_review_source(
                from,
                &review.reviewer,
                &ReviewSource {
                    via: via.to_string(),
                    source: format!("leep:taken-back-on:{id}"),
                    timestamp,
                },
            )
            .await?;
            repo.put_review(
                from,
                &Review {
                    reviewer: review.reviewer.clone(),
                    verdict: review.verdict,
                    comment: format!(
                        "{} on {id}, which makes this change",
                        review.verdict.as_str()
                    ),
                    timestamp,
                },
                posted.clone(),
            )
            .await?;
            written.push(from);
        }
        Ok(written)
    }

    /// The `GET .../review-status` answer: `id` judged against the current
    /// head of `target_ref` as the land policy judges it, with its own
    /// reviews and any carried from an origin it reproduces (ADR 0085).
    /// `on_refs` are the refs to report as already holding `id`, among
    /// `target_ref` and `policy_refs`. `refused` is set only where a land on
    /// `target_ref` would be refused: `requires_review` says the ref needs
    /// reviews at all.
    pub async fn status(
        &self,
        repo: &Repo,
        id: ChangesetId,
        target_ref: &str,
        requires_review: bool,
        policy_refs: &[String],
    ) -> Result<ReviewStatusResponse> {
        repo.get_changeset(id).await?;
        let head = repo.meta().get_ref(target_ref).await?;
        let mut owners = OwnersResolver::new(repo, head).await?;
        let mut origins = Origins::default();
        // One cache for the judging and the squash check, as a land keeps
        // it: its `unreadable` names the reviews the land would name.
        let mut seen = CarryCache::default();
        let (review, unread) = self
            .judge(
                repo,
                id,
                target_ref,
                &mut owners,
                &mut seen,
                Some(&mut origins),
            )
            .await?;
        let on_refs = {
            let mut refs = vec![target_ref.to_string()];
            refs.extend(policy_refs.iter().filter(|r| *r != target_ref).cloned());
            repo.refs_holding(id, &refs).await?
        };
        // A changeset already in the target's history has nothing left to
        // refuse: by the land's own test (`new_history` skips the head and
        // its ancestors through any parent), not `on_refs`'s first-parent
        // one, so a changeset merged in through a second parent counts.
        // On another ref only (a release branch) a land on the target is
        // still judged.
        let landed = match head {
            Some(h) => repo.is_ancestor(id, h).await?,
            None => false,
        };
        let refused = if requires_review && !landed {
            bad_owners_text(repo, id).await?.or(unread)
        } else {
            None
        };
        // As the land judges it: a squash of a reviewed branch is approved
        // by the branch's reviews.
        let squash_of = if review.approved() || refused.is_some() {
            None
        } else {
            self.squash_judged(repo, id, target_ref, &review, &mut owners, &mut seen)
                .await?
        };
        if let Some(tip) = squash_of {
            origins.list.push(OriginStatus {
                from: tip,
                reviews: Vec::new(),
                carried: true,
                differs: Vec::new(),
                reason: Some(format!(
                    "a squash of {tip}, and every changeset it holds is approved for \
                     {target_ref}"
                )),
                not_counted: Vec::new(),
            });
        }
        // The carry rule of each path, so a reviewer sees where only an
        // identical change keeps their verdict (ADR 0092).
        // And which OWNERS files name each path's owners, so a refused
        // author sees the rule that matched.
        let mut carry = Vec::with_capacity(review.paths.len());
        let merges = repo.carry_merges(target_ref);
        for p in &review.paths {
            let mut scope = CarryScope::for_ref(merges, Some(&mut owners));
            let source = scope.identical_only(&self.rules, &p.path).await?;
            let files = owners.owners_files_of(&p.path).await?;
            carry.push((source, files));
        }
        Ok(ReviewStatusResponse {
            changeset: id,
            target_ref: target_ref.to_string(),
            approved: (review.approved() || squash_of.is_some()) && refused.is_none(),
            on_refs,
            paths: review
                .paths
                .into_iter()
                .zip(carry)
                .map(|(p, (source, owners_files))| PathReview {
                    path: p.path,
                    rule: match squash_of {
                        Some(_) if p.rule == PathRule::Pending => "squash".to_string(),
                        _ => p.rule.label(),
                    },
                    owners: p.owners,
                    approved_by: p.approved_by,
                    carried_from: match squash_of {
                        Some(tip) if p.rule == PathRule::Pending => Some(tip),
                        _ => p.carried_from,
                    },
                    carried_rule: p.carried_rule.map(|r| r.name().to_string()),
                    carry: Some(
                        if source.is_some() {
                            "identical"
                        } else {
                            "merged"
                        }
                        .to_string(),
                    ),
                    owners_files,
                    carry_source: source.map(|s| s.to_string()),
                    unreadable_by: p
                        .rejected_by
                        .iter()
                        .filter(|n| seen.unreadable.contains(*n))
                        .cloned()
                        .collect(),
                    approvable: None,
                    rejected_by: p.rejected_by,
                })
                .collect(),
            origins: origins.list,
            refused,
            review_required: Some(requires_review && !landed),
        })
    }

    /// Sets `approvable` on each path of `st` still pending or rejected that
    /// has owners: whether one of them may approve it now. An owner may when
    /// `POST /v1/review-requests` would take it as a reviewer: a token in
    /// `may_review`, or a delegated identity with the review grant
    /// ([`Self::may_review`]), and not of the author's lineage. For write
    /// callers only, who can learn the same by naming the owners there.
    pub async fn mark_approvable(
        &self,
        repo: &Repo,
        st: &mut ReviewStatusResponse,
        may_review: &HashSet<String>,
        siblings: bool,
    ) -> Result<()> {
        let author = repo
            .created_by_through_rebases(st.changeset)
            .await?
            .map(|c| c.principal);
        let mut known: HashMap<String, bool> = HashMap::new();
        for p in &mut st.paths {
            if !(p.rule == "pending" || p.rule == "rejected") || p.owners.is_empty() {
                continue;
            }
            let mut any = false;
            for o in &p.owners {
                let ok = match known.get(o) {
                    Some(ok) => *ok,
                    None => {
                        let may = may_review.contains(o) || self.may_review(repo, o).await?;
                        let family = author.as_deref().is_some_and(|a| {
                            crate::review_lineage::refusal_text(o, a, siblings).is_some()
                        });
                        known.insert(o.clone(), may && !family);
                        may && !family
                    }
                };
                if ok {
                    any = true;
                    break;
                }
            }
            p.approvable = Some(any);
        }
        Ok(())
    }
}

/// The refusal for an `OWNERS` line `id` writes that starts with `carry`
/// but is no directive (ADR 0092): a misspelled `carry identical` must not
/// land and leave the directory on the looser default unnoticed. Or for a
/// CODEOWNERS-style rule such as `* alice bob`, read as one owner name that
/// nobody has, which would leave the directory unapprovable.
async fn bad_owners_text(repo: &Repo, id: ChangesetId) -> Result<Option<String>> {
    Ok(repo.bad_owners_line(id).await?.map(|bad| match bad {
        BadOwnersLine::Carry(line) => format!(
            "changeset {id} has an OWNERS line that is no directive: {line} \
             (write `carry identical` or `carry merged`)"
        ),
        BadOwnersLine::Pattern(line) => format!(
            "changeset {id} has an OWNERS line shaped like a CODEOWNERS rule: {line}; \
             an OWNERS file takes one owner name per line and no patterns, and owns \
             its directory and everything below it (write each owner on a line of \
             its own, in the OWNERS file of the directory they own)"
        ),
    }))
}

/// `land` onto any of `refs` needs every changeset it adds to be approved.
pub struct RequireReview {
    service: Arc<ReviewService>,
    refs: HashSet<String>,
}

impl RequireReview {
    pub fn new(service: Arc<ReviewService>, refs: impl IntoIterator<Item = String>) -> Self {
        RequireReview {
            service,
            refs: refs.into_iter().collect(),
        }
    }
}

/// Approvals set aside (ADR 0085 rule 4) are named when the path they would
/// have approved still needs one: without them the refusal reads as if the
/// approval were lost. Past [`MAX_NOT_COUNTED_NAMED`] they are counted.
fn blocker_text(
    id: ChangesetId,
    p: &leep_derive::review::PathStatus,
    origins: &Origins,
    unreadable: &HashSet<String>,
) -> String {
    let why = match p.rule {
        PathRule::Rejected => {
            let (lost, given): (Vec<&String>, Vec<&String>) =
                p.rejected_by.iter().partition(|n| unreadable.contains(*n));
            let mut parts = Vec::new();
            if !given.is_empty() {
                let names: Vec<&str> = given.iter().map(|n| n.as_str()).collect();
                parts.push(format!("rejected by {}", names.join(", ")));
            }
            match lost.as_slice() {
                [] => {}
                [one] => parts.push(format!(
                    "has a review by {one} that cannot be read; {one} must give it again"
                )),
                many => {
                    let names: Vec<&str> = many.iter().map(|n| n.as_str()).collect();
                    parts.push(format!(
                        "has reviews by {} that cannot be read; each must give theirs again",
                        names.join(", ")
                    ))
                }
            }
            parts.join("; ")
        }
        _ if p.owners.is_empty() => "needs approval from any reviewer".to_string(),
        _ => format!("needs approval from one of [{}]", p.owners.join(", ")),
    };
    let mut text = format!(
        "changeset {id} {NEEDS_REVIEW_MARKER}: path {} {why}",
        p.path
    );
    if p.rule == PathRule::Rejected {
        return text;
    }
    let covering = origins.list.iter().filter(|o| {
        origins
            .covers
            .get(&o.from)
            .is_some_and(|paths| paths.contains(&p.path))
    });
    let set_aside: Vec<(ChangesetId, &NotCounted)> = covering
        .flat_map(|o| o.not_counted.iter().map(move |n| (o.from, n)))
        .collect();
    for (from, n) in set_aside.iter().take(MAX_NOT_COUNTED_NAMED) {
        text.push_str(&format!(
            "; the approval by {} of {from} does not count here: {}",
            n.reviewer, n.reason
        ));
    }
    if set_aside.len() > MAX_NOT_COUNTED_NAMED {
        let more = set_aside.len() - MAX_NOT_COUNTED_NAMED;
        let rest = if more == 1 {
            "approval that does not count here"
        } else {
            "approvals that do not count here"
        };
        text.push_str(&format!("; and {more} more {rest}"));
    }
    text
}

#[async_trait]
impl LandPolicy for RequireReview {
    fn applies_to(&self, target_ref: &str) -> bool {
        self.refs.contains(target_ref)
    }

    fn requires_review(&self, target_ref: &str) -> bool {
        self.applies_to(target_ref)
    }

    /// Owners come from the head's tree, so a decision is only good for it.
    fn depends_on_head(&self) -> bool {
        true
    }

    async fn check_land(
        &self,
        repo: &Repo,
        target_ref: &str,
        head: Option<ChangesetId>,
        new_history: &[ChangesetId],
    ) -> Result<()> {
        let mut owners = OwnersResolver::new(repo, head).await?;
        let mut seen = CarryCache::default();
        for id in new_history {
            if let Some(why) = bad_owners_text(repo, *id).await? {
                tracing::info!(%id, target_ref, "land refused: bad OWNERS line");
                return Err(Error::Policy(why));
            }
            let mut origins = Origins::default();
            let (review, unread) = self
                .service
                .judge(
                    repo,
                    *id,
                    target_ref,
                    &mut owners,
                    &mut seen,
                    Some(&mut origins),
                )
                .await?;
            // Coded `invalid`, not `needs_review`: asking for a review, which
            // is what clients do with that code, cannot help here.
            if let Some(why) = unread {
                tracing::info!(%id, target_ref, "land refused: too many origins");
                return Err(Error::Policy(why));
            }
            if let Some(p) = review.first_blocker() {
                if let Some(tip) = self
                    .service
                    .squash_judged(repo, *id, target_ref, &review, &mut owners, &mut seen)
                    .await?
                {
                    tracing::info!(%id, %tip, target_ref, "squash approved by its tip's reviews");
                    continue;
                }
                tracing::info!(%id, target_ref, path = %p.path, "land refused: needs review");
                // Said by kind, not by the words, which quote paths: a
                // land check may answer conflicts before this (ADR 0060,
                // amendment of 2026-12-27); never a rejection.
                if p.rule != PathRule::Rejected {
                    leep_derive::first_blocker_awaits_approval();
                }
                return Err(Error::Policy(blocker_text(
                    *id,
                    p,
                    &origins,
                    &seen.unreadable,
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(text: &str) -> String {
        ReviewPolicy::parse(text).err().expect("should be rejected")
    }

    #[test]
    fn parses_a_full_file() {
        let p = ReviewPolicy::parse(
            r#"{"refs":["main","release/1"],
                "auto_approve":["comment_only","whitespace_only","docs_only"],
                "docs_globs":["**/*.md","docs/**"]}"#,
        )
        .unwrap();
        assert_eq!(p.refs, ["main", "release/1"]);
        assert!(p.rules.enabled(AutoRule::CommentOnly));
        assert!(p.rules.is_docs("docs/a/b.png"));
        assert_eq!(p.rules.identical_only_glob("Cargo.lock"), None);
    }

    #[test]
    fn identical_only_globs_need_no_auto_rule_and_name_the_first_match() {
        let p = ReviewPolicy::parse(
            r#"{"identical_only_globs":["**/Cargo.lock","*.lock","migrations/**"]}"#,
        )
        .unwrap();
        assert_eq!(p.identical_only_globs.len(), 3);
        assert_eq!(
            p.rules.identical_only_glob("Cargo.lock"),
            Some("**/Cargo.lock")
        );
        assert_eq!(
            p.rules.identical_only_glob("a/Cargo.lock"),
            Some("**/Cargo.lock")
        );
        assert_eq!(p.rules.identical_only_glob("yarn.lock"), Some("*.lock"));
        assert_eq!(p.rules.identical_only_glob("a/yarn.lock"), None);
        assert_eq!(
            p.rules.identical_only_glob("migrations/1.sql"),
            Some("migrations/**")
        );
        assert_eq!(p.rules.identical_only_glob("src/lib.rs"), None);
    }

    #[test]
    fn every_field_is_optional() {
        let p = ReviewPolicy::parse("{}").unwrap();
        assert!(p.refs.is_empty());
        assert!(!p.rules.enabled(AutoRule::CommentOnly));
    }

    #[test]
    fn rejects_bad_files() {
        assert!(err("nope").contains("bad JSON"));
        assert!(err(r#"{"refs":[],"mystery":1}"#).contains("unknown field"));
        assert!(err(r#"{"refs":[" "]}"#).contains("empty ref"));
        let e = err(r#"{"auto_approve":["everything"]}"#);
        assert!(
            e.contains("everything") && e.contains("comment_only"),
            "{e}"
        );
        assert!(err(r#"{"auto_approve":["docs_only"]}"#).contains("docs_globs"));
        assert!(err(r#"{"docs_globs":["a"]}"#).contains("docs_only"));
        assert!(
            err(r#"{"auto_approve":["docs_only"],"docs_globs":["["]}"#).contains("bad docs glob")
        );
        assert!(err(r#"{"auto_approve":"comment_only"}"#).contains("bad JSON"));
        assert!(err(r#"{"identical_only_globs":["["]}"#).contains("bad identical_only glob"));
    }

    /// Set-aside approvals are named only beside a path their origin would
    /// have approved, and past the cap only counted.
    #[test]
    fn a_refusal_names_set_aside_approvals_up_to_the_cap() {
        use leep_core::Hash;
        let id = ChangesetId(Hash::of_blob(b"id"));
        let path = |p: &str| RepoPath::new(p).unwrap();
        let blocked = leep_derive::review::PathStatus {
            path: path("a.rs"),
            rule: PathRule::Pending,
            owners: vec!["rhea".into()],
            approved_by: vec![],
            rejected_by: vec![],
            carried_from: None,
            carried_rule: None,
        };
        let origin = |seed: &[u8], names: usize| OriginStatus {
            from: ChangesetId(Hash::of_blob(seed)),
            reviews: vec![],
            carried: true,
            differs: vec![],
            reason: None,
            not_counted: (0..names)
                .map(|i| NotCounted {
                    reviewer: format!("o/w{i}"),
                    reason: "same lineage".into(),
                })
                .collect(),
        };
        let mut origins = Origins::default();
        // Covers a.rs, with the cap's worth of set-aside approvals.
        let near = origin(b"near", MAX_NOT_COUNTED_NAMED);
        origins.covers.insert(near.from, [path("a.rs")].into());
        // Covers only b.rs: never named beside a.rs.
        let far = origin(b"far", 3);
        origins.covers.insert(far.from, [path("b.rs")].into());
        origins.list = vec![near.clone(), far.clone()];

        let text = blocker_text(id, &blocked, &origins, &HashSet::new());
        assert_eq!(
            text.matches("does not count here").count(),
            MAX_NOT_COUNTED_NAMED,
            "{text}"
        );
        assert!(!text.contains("more approvals"), "{text}");
        assert!(!text.contains(&far.from.to_string()), "{text}");
        assert!(
            text.contains(&format!(
                "; the approval by o/w0 of {} does not count here: same lineage",
                near.from
            )),
            "{text}"
        );

        // One past the cap: the extra one is counted, not named.
        let mut over = origin(b"over", 1);
        over.not_counted[0].reviewer = "o/extra".into();
        origins.covers.insert(over.from, [path("a.rs")].into());
        origins.list.push(over);
        let text = blocker_text(id, &blocked, &origins, &HashSet::new());
        assert!(!text.contains("o/extra"), "{text}");
        assert!(
            text.ends_with("; and 1 more approval that does not count here"),
            "{text}"
        );

        // A rejected path names none.
        let rejected = leep_derive::review::PathStatus {
            rule: PathRule::Rejected,
            rejected_by: vec!["bo".into()],
            ..blocked
        };
        let text = blocker_text(id, &rejected, &origins, &HashSet::new());
        assert!(!text.contains("does not count"), "{text}");
    }

    /// The index changes what a decision costs, never what it counts: listed
    /// reviewers, strangers, and delegated ones that are live, expired,
    /// revoked by name or by a token above theirs, or under a root that may
    /// not spawn.
    #[tokio::test]
    async fn the_index_and_the_lookup_of_every_reviewer_agree() {
        index_and_lookup_agree(Arc::new(leep_core::memory::MemoryMetaStore::new())).await;
    }

    #[tokio::test]
    async fn the_index_and_the_lookup_of_every_reviewer_agree_on_sqlite() {
        let d = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", d.path().join("m.db").display());
        let meta = leep_meta::SqliteMetaStore::connect(&url).await.unwrap();
        index_and_lookup_agree(Arc::new(meta)).await;
    }

    #[tokio::test]
    async fn the_index_and_the_lookup_of_every_reviewer_agree_on_postgres() {
        let Some(db) = leep_meta::pg_test::TestDb::create("leep_test_review_index_agree") else {
            return;
        };
        let meta = leep_meta::PostgresMetaStore::connect(&db.url)
            .await
            .unwrap();
        index_and_lookup_agree(Arc::new(meta)).await;
    }

    async fn index_and_lookup_agree(meta: Arc<dyn leep_core::MetaStore>) {
        let repo = Repo::new(Arc::new(leep_core::memory::MemoryBlobStore::new()), meta);
        if repo.review_index_complete().await.unwrap().is_none() {
            repo.mark_review_index_complete(Vec::new()).await.unwrap();
        }
        let rules = ReviewPolicy::parse("{}").unwrap().rules;
        let service = ReviewService::new(vec!["ann".into(), "bob".into()], rules)
            .with_delegated_roots(vec![("root".into(), None)])
            .with_revoked(vec!["root/gone".into(), "jti:above".into()]);
        let now = leep_core::store::unix_now();
        let who = [
            ("ann", None, true),
            ("bob", None, true),
            ("stranger", None, false),
            ("root/live", Some((now + 3600, "")), true),
            ("root/late", Some((now - 1, "")), false),
            ("root/gone", Some((now + 3600, "")), false),
            ("root/gone/child", Some((now + 3600, "")), false),
            ("root/under", Some((now + 3600, "above")), false),
            ("root/unlisted", None, false),
            ("other/live", Some((now + 3600, "")), false),
        ];
        for (name, token, _) in &who {
            if let Some((expires, above)) = token {
                let row = DelegatedReviewer {
                    name: name.to_string(),
                    expires: *expires,
                    jti: format!("id-{name}"),
                };
                let above: Vec<String> = above.split_terminator(',').map(String::from).collect();
                repo.note_delegated_reviewer(&row, &above).await.unwrap();
            }
        }
        // Each changeset by another choice of the reviewers.
        let mut ids = Vec::new();
        let mut want: HashMap<ChangesetId, Vec<String>> = HashMap::new();
        for mask in 0..1u32 << who.len() {
            if mask % 7 != 0 {
                continue;
            }
            let cs = leep_core::Changeset {
                parents: vec![],
                author: "t".into(),
                timestamp: 0,
                message: mask.to_string(),
                changes: Default::default(),
                extra: Default::default(),
            };
            let id = repo.create_changeset(cs).await.unwrap();
            ids.push(id);
            for (i, (name, _, counts)) in who.iter().enumerate() {
                if mask & 1 << i == 0 {
                    continue;
                }
                let review = Review {
                    reviewer: name.to_string(),
                    verdict: Verdict::Approve,
                    comment: String::new(),
                    timestamp: i as i64,
                };
                repo.put_review(id, &review, Posted::Unknown).await.unwrap();
                if *counts {
                    want.entry(id).or_default().push(name.to_string());
                }
            }
        }
        let names = |found: HashMap<ChangesetId, Vec<Review>>| -> HashMap<_, Vec<String>> {
            let names = |r: Vec<Review>| r.into_iter().map(|r| r.reviewer).collect();
            found.into_iter().map(|(id, r)| (id, names(r))).collect()
        };
        for indexed in [true, false] {
            if !indexed {
                repo.unmark_review_index().await.unwrap();
            }
            let mut seen = CarryCache::default();
            let found = service.reviews_of(&repo, &ids, &mut seen).await.unwrap();
            assert_eq!(names(found), want, "indexed: {indexed}");
            if indexed {
                // A row that does not decode: that changeset is looked up
                // the old way, with the same answer.
                use leep_core::review_index::{index_key, REVIEW_INDEX_KIND};
                let id = *want.keys().next().unwrap();
                let key = index_key(id, &leep_core::review::review_key(id, "zz"));
                let meta = repo.meta();
                meta.put_derived(REVIEW_INDEX_KIND, &key, bytes::Bytes::from_static(b"\xff"))
                    .await
                    .unwrap();
                let mut seen = CarryCache::default();
                let found = service.reviews_of(&repo, &ids, &mut seen).await.unwrap();
                assert_eq!(names(found), want, "with a row that does not decode");
                meta.delete_derived_keys(&[REVIEW_INDEX_KIND], &[key])
                    .await
                    .unwrap();
            }
        }
    }

    #[test]
    fn missing_file_names_the_path() {
        let e = ReviewPolicy::from_file(Path::new("/nonexistent/policy.json"))
            .err()
            .unwrap();
        assert!(e.contains("/nonexistent/policy.json"), "{e}");
    }
}

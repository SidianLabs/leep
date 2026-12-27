//! A `rebased-origin-v1` row that does not decode, met by a land's scan of
//! the head's recent history ([`Repo::landed_copy`]).
//!
//! The scan reads the row of every changeset in the window, so failing on
//! any one that does not decode failed every non-fast-forward land onto the
//! ref until it was repaired. Skipping it is not safe either: if the
//! damaged row is the copy of the changeset being landed, or of one on its
//! chain, the scan then misses an earlier land and the change goes in
//! twice. So the damaged row's changeset decides: a land whose chain its
//! `leep.rebased_from` reaches, or, with no claim to read, a land of a
//! changeset it looks like (a copy keeps its original's author, timestamp
//! and message), is refused with a 400 naming the row; any other goes on,
//! and the row is counted and logged once.
//!
//! The claim may only refuse, never make a land look done. Only the server's
//! rebase writes these rows, and with them the copies' claims, so a row
//! exists only for a server copy and the claim beside it is the server's
//! own. A client can write any claim on a changeset it makes, but that
//! changeset has no row, so it is never judged here: blocking someone
//! else's land would take a row of a server copy that does not decode,
//! which is store damage, not anything a client can send.

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};

use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::{ChangesetId, Error, Result};

use crate::land_window::Window;
use crate::signatures::{MAX_REBASE_CHAIN, REBASED_ORIGIN_KIND};
use crate::Repo;

/// The command that rewrites a damaged row, named in the refusal.
pub(crate) const REPAIR_COMMAND: &str = "leep-server repair rebased-origin";

/// The `rebased-origin-v1` rows a land or a batch has read, kept for its
/// other scans: each changeset's origin (`None` for no row) through
/// `Deref`, and apart from them the rows that do not decode with what their
/// changesets claim, so that a stack, which scans once per member, reads a
/// damaged row, its changeset and its chain once.
#[derive(Debug, Default)]
pub(crate) struct Origins {
    rows: HashMap<ChangesetId, Option<ChangesetId>>,
    /// Changesets whose row does not decode, and what their claim names
    /// once read.
    damaged: HashMap<ChangesetId, Option<Vec<ChangesetId>>>,
    /// The stretch of the head's line the last scan answered from.
    pub(crate) window: Window,
}

impl Deref for Origins {
    type Target = HashMap<ChangesetId, Option<ChangesetId>>;
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl DerefMut for Origins {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rows
    }
}

impl Origins {
    /// Whether `id`'s row was read and does not decode.
    pub(crate) fn is_damaged(&self, id: &ChangesetId) -> bool {
        self.damaged.contains_key(id)
    }

    pub(crate) fn note_damaged(&mut self, id: ChangesetId) {
        self.damaged.entry(id).or_insert(None);
    }

    /// Forget everything, the damaged rows too.
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
        self.damaged.clear();
        self.window = Window::default();
    }
}

impl Repo {
    /// Of `damaged` (changesets in the scan window whose rows do not
    /// decode), the first that may be a copy of one of `targets` refuses
    /// the land (400): its claim reaches a target or a target's chain, or,
    /// with no claim to read or a chain cut off at [`MAX_REBASE_CHAIN`], it
    /// looks like a target. The others are counted and logged, each once in
    /// this process.
    pub(crate) async fn judge_damaged_origins(
        &self,
        targets: &HashSet<ChangesetId>,
        damaged: &[ChangesetId],
        origins: &mut Origins,
    ) -> Result<()> {
        if damaged.is_empty() {
            return Ok(());
        }
        // The targets and what they were copied from: a copy of either
        // holds the same change.
        let mut related = targets.clone();
        let mut cut = false;
        for &t in targets {
            let (chain, at_cap) = self.origins_by_row_or_claim(t, origins).await?;
            related.extend(chain);
            cut |= at_cap;
        }
        for &d in damaged {
            let claims = self.claim_of(d, origins).await?;
            let mut reach = claims.clone();
            let mut d_cut = false;
            for &c in &claims {
                let (chain, at_cap) = self.origins_by_row_or_claim(c, origins).await?;
                reach.extend(chain);
                d_cut |= at_cap;
            }
            let mut hit = reach.into_iter().find(|c| related.contains(c));
            // Nothing to follow, or a chain past what is followed: a copy
            // keeps its original's author, timestamp and message.
            if hit.is_none() && (claims.is_empty() || cut || d_cut) {
                for &t in targets {
                    let alike = match self.looks_like(t, vec![d]).await {
                        Ok(like) => like.contains(&d),
                        // A target swept cannot be compared: refuse.
                        Err(Error::NotFound(_))
                            if self.meta().get_changeset(&t).await?.is_none() =>
                        {
                            true
                        }
                        Err(e) => return Err(e),
                    };
                    if alike {
                        hit = Some(t);
                        break;
                    }
                }
            }
            if let Some(hit) = hit {
                tracing::warn!(
                    copy = %d,
                    of = %hit,
                    "{REBASED_ORIGIN_KIND} row does not decode on a changeset that may be a \
                     copy of a land's; refused the land; repair it with `{REPAIR_COMMAND}`"
                );
                return Err(Error::Invalid(format!(
                    "cannot tell whether this land is already on the ref: the \
                     {REBASED_ORIGIN_KIND} row of {d}, a server copy in the ref's recent \
                     history that may be of {hit}, does not decode; the server's operator can \
                     repair it with `{REPAIR_COMMAND}`, then land again"
                )));
            }
        }
        for &d in damaged {
            self.note_damaged_origin(d, "land");
        }
        Ok(())
    }

    /// A row that does not decode, which `at` went past: logged and counted
    /// once per server, whichever reader met it first.
    pub(crate) fn note_damaged_origin(&self, d: ChangesetId, at: &'static str) {
        let fresh = self
            .land_queues
            .damaged_origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(d);
        if fresh {
            metrics::counter!("leep_land_damaged_origin_rows_total").increment(1);
            tracing::warn!(
                copy = %d,
                at,
                "{REBASED_ORIGIN_KIND} row does not decode; what it is not related to goes on; \
                 repair it with `{REPAIR_COMMAND}`"
            );
        }
    }

    /// What `id`'s `leep.rebased_from` names, read once per land. A
    /// changeset no longer stored names nothing.
    async fn claim_of(&self, id: ChangesetId, origins: &mut Origins) -> Result<Vec<ChangesetId>> {
        if let Some(Some(known)) = origins.damaged.get(&id) {
            return Ok(known.clone());
        }
        let claims: Vec<ChangesetId> = match self.meta().get_changeset(&id).await? {
            Some(cs) => cs
                .extra
                .get(EXTRA_REBASED_FROM)
                .map(|v| {
                    v.split(',')
                        .filter_map(|s| s.trim().parse::<ChangesetId>().ok())
                        .collect()
                })
                .unwrap_or_default(),
            None => Vec::new(),
        };
        origins.damaged.insert(id, Some(claims.clone()));
        Ok(claims)
    }

    /// `id`'s chain of originals, nearest first, up to
    /// [`MAX_REBASE_CHAIN`] links, and whether it went on past them: each by
    /// its row, or by its claim where the row does not decode. Used only to
    /// decide a refusal, so a claim read here never makes anything look
    /// landed.
    async fn origins_by_row_or_claim(
        &self,
        id: ChangesetId,
        origins: &mut Origins,
    ) -> Result<(Vec<ChangesetId>, bool)> {
        let mut out = Vec::new();
        let mut seen = HashSet::from([id]);
        let mut next = vec![id];
        while let Some(cur) = next.pop() {
            if out.len() >= MAX_REBASE_CHAIN {
                return Ok((out, true));
            }
            let found = if let Some(o) = origins.get(&cur) {
                o.iter().copied().collect()
            } else if origins.is_damaged(&cur) {
                self.claim_of(cur, origins).await?
            } else {
                match self.rebased_origin(cur).await {
                    Ok(o) => {
                        origins.insert(cur, o);
                        o.into_iter().collect()
                    }
                    Err(Error::Encoding(_)) => {
                        origins.note_damaged(cur);
                        self.claim_of(cur, origins).await?
                    }
                    Err(e) => return Err(e),
                }
            };
            for o in found {
                if seen.insert(o) {
                    out.push(o);
                    next.push(o);
                }
            }
        }
        Ok((out, false))
    }
}

//! Which review ref tips the default ref's recent line holds as a copy,
//! read once per head of the default ref, not per ref or per land.
//!
//! A land the server rebased stores a copy of the tip, with a
//! `rebased-origin-v1` row that only the server writes: the default ref
//! then holds the ref, though not as an ancestor. A changeset that only
//! claims a tip in `leep.rebased_from` (a conflict resolved by hand and
//! landed) proves nothing about the rest of the ref, so it holds nothing:
//! `leep who` still names the ref, with the copy beside it, and the land
//! notices leave it out, since what it overlaps is on the default ref
//! already (ADR 0154).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::{ChangesetId, Error, Result};

use crate::land::LANDED_COPY_SCAN;
use crate::Repo;

/// Links followed back from one changeset of the line, by row or claim.
const CHAIN: usize = 8;
/// Changesets known before the line is read again from its head.
const MAX_KNOWN: usize = 4 * LANDED_COPY_SCAN;

/// What the line of one head of the default ref copies.
#[derive(Clone, Default)]
pub(crate) struct MainLine {
    head: Option<ChangesetId>,
    /// Changesets of the line already looked at.
    seen: HashSet<ChangesetId>,
    /// Each original the server copied onto the line, row by row, and the
    /// copy on the line.
    copies: HashMap<ChangesetId, ChangesetId>,
    /// Each original some link only claims, and the changeset on the line.
    claims: HashMap<ChangesetId, ChangesetId>,
}

/// How the default ref's line holds a tip that is not its ancestor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnLine {
    /// The server's copy, by its rows: it holds the ref.
    Copied(ChangesetId),
    /// A changeset that names it, by a claim somewhere on the way.
    Reworked(ChangesetId),
}

impl MainLine {
    /// The head it was read for.
    #[cfg(test)]
    pub(crate) fn head(&self) -> Option<ChangesetId> {
        self.head
    }

    fn find(&self, tip: ChangesetId) -> Option<OnLine> {
        self.copies
            .get(&tip)
            .map(|c| OnLine::Copied(*c))
            .or_else(|| self.claims.get(&tip).map(|c| OnLine::Reworked(*c)))
    }
}

impl Repo {
    /// How the line of `default_head` holds `tip`, if by a copy.
    pub(crate) async fn on_main_line(
        &self,
        tip: ChangesetId,
        default_head: ChangesetId,
    ) -> Result<Option<OnLine>> {
        Ok(self.main_line(default_head).await?.find(tip))
    }

    /// The line of `head`, worked out once per head: from the last head's
    /// when `head` is above it, only the changesets that are new, or else
    /// from `head`, up to [`LANDED_COPY_SCAN`] changesets by hops. The read
    /// runs in a task of its own: a land's notices wait 50 ms, and a read
    /// they cut off would otherwise start again at every land.
    async fn main_line(&self, head: ChangesetId) -> Result<Arc<MainLine>> {
        if let Ok(slot) = self.review_overlaps.main_line.try_lock() {
            if slot.head == Some(head) {
                return Ok(slot.clone());
            }
        }
        let repo = self.clone();
        tokio::spawn(async move { repo.read_main_line(head).await })
            .await
            .map_err(|e| Error::Other(format!("reading the default ref's line: {e}")))?
    }

    async fn read_main_line(&self, head: ChangesetId) -> Result<Arc<MainLine>> {
        let mut slot = self.review_overlaps.main_line.lock().await;
        if slot.head == Some(head) {
            return Ok(slot.clone());
        }
        let keep = match slot.head {
            // A head moved back or away, or one not readable: read anew.
            Some(old) if slot.seen.len() < MAX_KNOWN => {
                matches!(self.is_ancestor(old, head).await, Ok(true))
            }
            _ => false,
        };
        let mut line = if keep {
            (**slot).clone()
        } else {
            MainLine::default()
        };
        line.head = Some(head);
        let mut next = VecDeque::from([head]);
        let mut looked = 0;
        while let Some(id) = next.pop_front() {
            if !line.seen.insert(id) {
                continue;
            }
            self.copied_by(id, &mut line).await?;
            looked += 1;
            if looked >= LANDED_COPY_SCAN {
                break;
            }
            for &p in self.parents(id).await?.iter() {
                if !line.seen.contains(&p) {
                    next.push_back(p);
                }
            }
        }
        metrics::counter!("leep_review_main_line_read_total").increment(looked as u64);
        let line = Arc::new(line);
        *slot = line.clone();
        Ok(line)
    }

    /// Note what `id`, on the line, copies: its row and its claim, and
    /// theirs, up to [`CHAIN`] links. A row reached only past a claim is a
    /// claim too. A copy always names its origin in `leep.rebased_from`,
    /// so a changeset without one is answered without reading its row.
    async fn copied_by(&self, id: ChangesetId, line: &mut MainLine) -> Result<()> {
        let mut seen = HashSet::from([id]);
        let mut next = vec![(id, true)];
        let mut links = 0;
        while let Some((cur, proven)) = next.pop() {
            if links >= CHAIN {
                break;
            }
            links += 1;
            let Some(cs) = self.meta().get_changeset(&cur).await? else {
                continue;
            };
            let Some(claim) = cs.extra.get(EXTRA_REBASED_FROM) else {
                continue;
            };
            let row = match self.rebased_origin(cur).await {
                Ok(o) => o,
                // A damaged row proves nothing; its claim still names.
                Err(Error::Encoding(_)) => None,
                Err(e) => return Err(e),
            };
            if let Some(o) = row {
                if seen.insert(o) {
                    let to = if proven {
                        &mut line.copies
                    } else {
                        &mut line.claims
                    };
                    to.entry(o).or_insert(id);
                    next.push((o, proven));
                }
            }
            for c in claim.split(',').filter_map(|s| s.trim().parse().ok()) {
                if Some(c) != row && seen.insert(c) {
                    line.claims.entry(c).or_insert(id);
                    next.push((c, false));
                }
            }
        }
        Ok(())
    }
}

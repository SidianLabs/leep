//! Which review refs the default ref's recent line holds as copies, read
//! once per head of the default ref, not per ref or per land (ADR 0154).
//!
//! The server's rebase stores a copy of a changeset with a
//! `rebased-origin-v1` row that only it writes. A land rebases a whole
//! stack, but a cherry-pick copies one changeset, so a ref counts as held
//! only when every changeset of it the default ref lacks as an ancestor has
//! such a copy on the line. A changeset that only claims one in
//! `leep.rebased_from` (a conflict resolved and landed) proves nothing.
//! Either way `leep who` still names a ref not held, with the copy of its
//! tip beside it, and the land notices leave it out only when every
//! changeset of it is on the line by a row or a claim.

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
/// Ids one `leep.rebased_from` may name; one that names more claims
/// nothing. Any writer chooses that text.
const MAX_CLAIMED: usize = 8;
/// Originals one line keeps, by row and by claim; past it nothing more is
/// noted, so a ref stays named and in the notices.
const MAX_NOTED: usize = 2 * MAX_KNOWN;
/// Lines kept, one per head: around a land on the default ref, requests
/// that carry the old head come in beside those with the new one.
const KEPT_LINES: usize = 4;
/// Changesets of a review ref looked at below its tip; past them it is
/// not judged held.
const STACK_WALK: usize = 256;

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

/// How the default ref's line holds one changeset that is not its ancestor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnLine {
    /// The server's copy, by its rows.
    Copied(ChangesetId),
    /// A changeset that names it, by a claim somewhere on the way.
    Reworked(ChangesetId),
}

/// How the default ref's line holds a review ref's tip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Judged {
    /// Every changeset of the ref the default ref lacks has the server's
    /// copy on the line.
    Held,
    /// The tip is on the line as `copy`, but not all of the ref is held so;
    /// `all` when every changeset of it is there by a row or a claim.
    Reworked { copy: ChangesetId, all: bool },
    /// The tip is not on the line.
    Open,
}

impl MainLine {
    /// The head it was read for.
    #[cfg(test)]
    pub(crate) fn head(&self) -> Option<ChangesetId> {
        self.head
    }

    fn find(&self, id: ChangesetId) -> Option<OnLine> {
        self.copies
            .get(&id)
            .map(|c| OnLine::Copied(*c))
            .or_else(|| self.claims.get(&id).map(|c| OnLine::Reworked(*c)))
    }

    fn noted(&self) -> usize {
        self.copies.len() + self.claims.len()
    }
}

impl Repo {
    /// How the line of `default_head` holds `id`, if by a copy.
    #[cfg(test)]
    pub(crate) async fn on_main_line(
        &self,
        id: ChangesetId,
        default_head: ChangesetId,
    ) -> Result<Option<OnLine>> {
        Ok(self.main_line(default_head).await?.find(id))
    }

    /// How the line of `default_head` holds the review ref at `tip`, which
    /// is not its ancestor: its changesets are walked down from the tip, to
    /// those `default_head` has, at most [`STACK_WALK`] of them. A merge
    /// among them is not judged, and neither is a ref past the bound: both
    /// count as missing.
    pub(crate) async fn judge_on_main_line(
        &self,
        tip: ChangesetId,
        default_head: ChangesetId,
    ) -> Result<Judged> {
        let line = self.main_line(default_head).await?;
        let copy = match line.find(tip) {
            Some(OnLine::Copied(c) | OnLine::Reworked(c)) => c,
            None => return Ok(Judged::Open),
        };
        let (mut rows, mut all) = (true, true);
        let mut seen = HashSet::from([tip]);
        let mut next = vec![tip];
        let mut walked = 0;
        while let Some(id) = next.pop() {
            if self.is_ancestor(id, default_head).await? {
                continue;
            }
            walked += 1;
            let parents = self.parents(id).await?;
            let on = line.find(id);
            if walked > STACK_WALK || parents.len() > 1 || on.is_none() {
                (rows, all) = (false, false);
                break;
            }
            if let Some(OnLine::Reworked(_)) = on {
                rows = false;
            }
            next.extend(parents.iter().filter(|p| seen.insert(**p)));
        }
        Ok(if rows {
            Judged::Held
        } else {
            Judged::Reworked { copy, all }
        })
    }

    /// The line of `head`, worked out once per head and kept for the last
    /// [`KEPT_LINES`] heads: from a kept line of a head below it, only the
    /// changesets that are new, or else from `head`, up to
    /// [`LANDED_COPY_SCAN`] changesets by hops. A line extended head by
    /// head knows up to about [`MAX_KNOWN`]. The read runs in a task of its
    /// own: a land's notices wait 50 ms, and a read they cut off would
    /// otherwise start again at every land.
    async fn main_line(&self, head: ChangesetId) -> Result<Arc<MainLine>> {
        if let Ok(lines) = self.review_overlaps.main_lines.try_lock() {
            if let Some(l) = lines.iter().find(|l| l.head == Some(head)) {
                return Ok(l.clone());
            }
        }
        let repo = self.clone();
        tokio::spawn(async move { repo.read_main_line(head).await })
            .await
            .map_err(|e| Error::Other(format!("reading the default ref's line: {e}")))?
    }

    async fn read_main_line(&self, head: ChangesetId) -> Result<Arc<MainLine>> {
        let mut lines = self.review_overlaps.main_lines.lock().await;
        if let Some(l) = lines.iter().find(|l| l.head == Some(head)) {
            return Ok(l.clone());
        }
        // The newest kept line of a head below this one. Never a line of a
        // head above it: after the default ref moved back, that line holds
        // copies this head does not. Nor a full one, which would note none
        // of the new copies.
        let mut from = None;
        let room = |l: &&Arc<MainLine>| l.seen.len() < MAX_KNOWN && l.noted() < MAX_NOTED;
        for l in lines.iter().filter(room) {
            if let Some(old) = l.head {
                if matches!(self.is_ancestor(old, head).await, Ok(true)) {
                    from = Some(l.clone());
                    break;
                }
            }
        }
        let mut line = from.map(|l| (*l).clone()).unwrap_or_default();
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
        #[cfg(test)]
        self.review_overlaps
            .main_line_reads
            .fetch_add(looked, std::sync::atomic::Ordering::SeqCst);
        let line = Arc::new(line);
        lines.push_front(line.clone());
        lines.truncate(KEPT_LINES);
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
            if links >= CHAIN || line.noted() >= MAX_NOTED {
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
            let named: Vec<ChangesetId> = claim
                .split(',')
                .filter_map(|s| s.trim().parse().ok())
                .take(MAX_CLAIMED + 1)
                .collect();
            if named.len() > MAX_CLAIMED {
                continue;
            }
            for c in named {
                if Some(c) != row && seen.insert(c) {
                    line.claims.entry(c).or_insert(id);
                    next.push((c, false));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use leep_core::api::LandResponse;
    use leep_core::{ChangesetId, Hash};

    use super::{MainLine, OnLine, MAX_NOTED};
    use crate::review_overlaps_tests::{base, put_ref, review, roomy};
    use crate::tests::commit;

    /// A kept line below the head that has noted all it may is not
    /// extended, which would note none of the new copies: the head is read
    /// anew, and a land's copy on it is found.
    #[tokio::test]
    async fn a_full_line_is_read_anew() {
        let r = roomy();
        let m = base(&r).await;
        let one = review(&r, "review/one", m, &["a"], "bea").await;
        let other = commit(&r, &[m], &[("c", Some("other\n"))], "other").await;
        put_ref(&r, "main", other, "ada").await;
        let mut full = MainLine {
            head: Some(m),
            seen: [m].into(),
            ..MainLine::default()
        };
        for i in 0..MAX_NOTED as u64 {
            let id = ChangesetId(Hash::of_blob(&i.to_le_bytes()));
            full.copies.insert(id, id);
        }
        r.review_overlaps
            .main_lines
            .lock()
            .await
            .push_front(Arc::new(full));
        let copy = match r.land(one, "main").await.unwrap() {
            LandResponse::Landed { landed, .. } => landed,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            r.on_main_line(one, copy).await.unwrap(),
            Some(OnLine::Copied(copy))
        );
    }
}

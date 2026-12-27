//! The head's recent first-parent line as the landed-copy scans of a batch
//! see it ([`Repo::landed_copy`]), kept from one scan to the next.
//!
//! Each land asks whether the ref already holds a copy of it, among as many
//! as [`LANDED_COPY_SCAN`] of the head's newest ancestors. The lands of a
//! batch ask it of the same stretch, one copy longer each time, so scanning
//! afresh made a land based far behind the head cost a thousand steps. The
//! window answers from a map of the origins in that stretch instead, but
//! only where that is the scan's own answer: one parent each, every row
//! read and sound, no copy of a copy. Where the window meets anything else
//! it ends, and a land based below that is scanned for in full.

use std::collections::{HashMap, VecDeque};

use leep_core::{ChangesetId, Result};

use crate::ancestry::Reader;
use crate::land::LANDED_COPY_SCAN;
use crate::land_damaged_origin::Origins;
use crate::Repo;

#[derive(Clone, Copy, Debug)]
struct Entry {
    id: ChangesetId,
    generation: u64,
    origin: Option<ChangesetId>,
}

/// Where the window goes on below its oldest entry.
#[derive(Clone, Copy, Debug)]
struct Below {
    id: ChangesetId,
    generation: u64,
    /// `id` is one the window cannot answer for.
    odd: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Window {
    /// Newest first.
    entries: VecDeque<Entry>,
    /// Each origin among the entries, with its newest copy.
    copies: HashMap<ChangesetId, (u64, ChangesetId)>,
    /// `None`: the oldest entry is a root.
    below: Option<Below>,
}

impl Window {
    fn push_newest(&mut self, e: Entry) {
        if let Some(o) = e.origin {
            self.copies.insert(o, (e.generation, e.id));
        }
        self.entries.push_front(e);
        if self.entries.len() > LANDED_COPY_SCAN {
            if let Some(old) = self.entries.pop_back() {
                if let Some(o) = old.origin {
                    if self.copies.get(&o).is_some_and(|c| c.1 == old.id) {
                        self.copies.remove(&o);
                    }
                }
                self.below = Some(Below {
                    id: old.id,
                    generation: old.generation,
                    odd: false,
                });
            }
        }
    }

    fn push_oldest(&mut self, e: Entry) {
        if let Some(o) = e.origin {
            self.copies.entry(o).or_insert((e.generation, e.id));
        }
        self.entries.push_back(e);
    }

    /// Whether the entries are all a scan down to `floor` would visit.
    fn covers(&self, floor: u64) -> bool {
        self.entries.len() >= LANDED_COPY_SCAN || self.below.is_none_or(|b| b.generation <= floor)
    }
}

/// A stretch read off the first-parent line.
struct Stretch {
    entries: Vec<Entry>,
    below: Option<Below>,
}

impl Repo {
    /// What [`Repo::landed_copy`] of `cs`, whose generation is `floor`, finds
    /// below `head`, when the window can tell: `None` when it cannot.
    pub(crate) async fn window_copy(
        &self,
        cs: ChangesetId,
        floor: u64,
        head: ChangesetId,
        origins: &mut Origins,
    ) -> Option<Option<ChangesetId>> {
        // The scan looks at the head however low it is, and from there only
        // at what is above `floor`. With the head above it too, all the scan
        // looks at is, which is what the window answers for.
        if self.generation(head).await.ok()? <= floor {
            return None;
        }
        // Taken, so that a failed read leaves no window half moved.
        let window = std::mem::take(&mut origins.window);
        let window = self.move_window(window, head, floor, origins).await.ok()?;
        // One the window cannot answer for ends it before its first entry.
        if window.entries.front().is_none_or(|e| e.id != head) {
            return None;
        }
        let found = match window.copies.get(&cs) {
            Some(&(generation, id)) if generation > floor => Some(Some(id)),
            _ => window.covers(floor).then_some(None),
        };
        origins.window = window;
        found
    }

    /// `window` moved up to `head`, and down as far as `floor` needs.
    async fn move_window(
        &self,
        mut window: Window,
        head: ChangesetId,
        floor: u64,
        origins: &mut Origins,
    ) -> Result<Window> {
        let top = window.entries.front().copied();
        if top.is_none_or(|t| t.id != head) {
            let generation = self.generation(head).await?;
            let until = top.map_or(floor, |t| t.generation.max(floor));
            let up = self
                .read_stretch(head, generation, until, LANDED_COPY_SCAN, origins)
                .await?;
            let joins = top.is_some_and(|t| up.below.is_some_and(|b| b.id == t.id && !b.odd));
            if joins {
                for e in up.entries.into_iter().rev() {
                    window.push_newest(e);
                }
            } else {
                window = Window {
                    below: up.below,
                    ..Window::default()
                };
                for e in up.entries {
                    window.push_oldest(e);
                }
            }
        }
        if let (false, Some(b)) = (window.covers(floor), window.below) {
            if !b.odd {
                let room = LANDED_COPY_SCAN - window.entries.len();
                let down = self
                    .read_stretch(b.id, b.generation, floor, room, origins)
                    .await?;
                for e in down.entries {
                    window.push_oldest(e);
                }
                window.below = down.below;
            }
        }
        Ok(window)
    }

    /// The first-parent line from `from` down to generation `floor`, at most
    /// `room` changesets of it, ending early at one the window cannot take.
    async fn read_stretch(
        &self,
        from: ChangesetId,
        generation: u64,
        floor: u64,
        room: usize,
        origins: &mut Origins,
    ) -> Result<Stretch> {
        let mut reader = Reader::default();
        let mut line = Vec::new();
        let mut below = Some(Below {
            id: from,
            generation,
            odd: false,
        });
        while let Some(b) = below {
            if line.len() >= room || b.generation <= floor {
                break;
            }
            let parents = reader.parents(self, b.id, b.generation).await?;
            if parents.len() > 1 {
                below = Some(Below { odd: true, ..b });
                break;
            }
            line.push((b.id, b.generation));
            below = match parents.first() {
                Some(&p) => Some(Below {
                    id: p,
                    generation: reader.generations(self, &[p], b.generation).await?[0],
                    odd: false,
                }),
                None => None,
            };
        }
        self.read_missing(line.iter().map(|l| l.0), origins).await?;
        let of: Vec<_> = line
            .iter()
            .filter_map(|(id, _)| origins.get(id).copied().flatten())
            .collect();
        self.read_missing(of.into_iter(), origins).await?;
        let mut entries = Vec::with_capacity(line.len());
        for (id, generation) in line {
            // No row in `origins` now is a damaged one.
            let sound = match origins.get(&id) {
                Some(None) => Some(None),
                Some(&Some(o)) => matches!(origins.get(&o), Some(None)).then_some(Some(o)),
                None => None,
            };
            let Some(origin) = sound else {
                below = Some(Below {
                    id,
                    generation,
                    odd: true,
                });
                break;
            };
            entries.push(Entry {
                id,
                generation,
                origin,
            });
        }
        Ok(Stretch { entries, below })
    }

    async fn read_missing(
        &self,
        ids: impl Iterator<Item = ChangesetId>,
        origins: &mut Origins,
    ) -> Result<()> {
        let want: Vec<_> = ids.filter(|id| !origins.contains_key(id)).collect();
        if !want.is_empty() {
            self.read_origins(want, origins).await?;
        }
        Ok(())
    }
}

//! Batched read-ahead for newest-first history walks (ADR 0030).
//!
//! A walk needs, per changeset, the changeset itself, its generation (to
//! order it) and often its root tree. Read one at a time, that is several
//! metadata round trips per step. [`ReadAhead`] guesses which changesets the
//! walk will reach next and reads them, their generations, root trees and
//! skiplists with one batched call of each kind, issued together.
//!
//! The guesses never change what a walk returns: the walk keeps its own
//! heap and `seen` set and asks for data by id. Whatever a batch did not
//! supply (a miss, an unreadable row, a failed batch) is read again by the
//! same single-item call as before, so derivation and errors happen exactly
//! where they did.
//!
//! Guesses come from two sources. A fetched changeset's parents are needed
//! when it pops. Its skiplist names first-parent ancestors 1, 2, 4, ...
//! steps up, with their generations; once a run of consecutive ancestors has
//! been fetched, their skiplists name every ancestor of the next run, so a
//! long chain is read a window at a time rather than one level per round
//! trip.
//!
//! What a read-ahead holds is bounded by bytes as well as by count: each
//! batch's changesets are read within [`BATCH_BYTES`], and the rest of a
//! batch of wide ones is guessed again rather than read. Past three batches
//! held it guesses no more, and what it holds furthest from the walk is let
//! go to be read again when the walk is near, at most once each. The bound
//! covers what is guessed; a parent the walk asks for itself, because it
//! needs its generation, is read whatever is held, and is let go like the
//! rest.
//!
//! The path walk (`path_history`) does not use this: each changeset it
//! yields is found in the index at the previous one's parents, so there is
//! nothing to read ahead of, and batches of one were slower than plain reads.

use std::collections::hash_map::Entry;
use std::collections::{BinaryHeap, HashMap, HashSet};

use leep_core::{Changeset, ChangesetId, Hash, Result};

use crate::derived::{decode_hash, decode_u64, DerivedKind, Generation, RootTree, Skiplist};
use crate::repo::RememberedRead;
use crate::Repo;

/// Most changesets one batch asks for, bounding both the read-ahead past
/// the end of a limited walk and the size of one query.
pub(crate) const MAX_BATCH: usize = 256;
/// Most batches one read-ahead issues together, for a walk that expects to
/// visit several batches' worth, so that a long log waits for several round
/// trips at once and decodes their answers on several threads. A batch is four
/// queries; two leave half of a 16-connection pool to other requests.
const MAX_LANES: usize = 2;

/// What one batch's changesets may hold decoded: four of the derivation's
/// windows (about 22 MiB), which 256 changesets of up to about 400 files
/// fit. A batch of wider ones is answered up to where this runs out, and
/// the rest wait, guessed again, for a later batch. It is also each read's
/// floor, so a batch is never asked for a sliver that would bring one
/// changeset per round trip. At one window a log of 400-file changesets
/// made several times the round trips that reads by count did.
pub(crate) const BATCH_BYTES: usize = 4 * crate::derived::wavefront::WINDOW_BYTES;

/// Changesets held, read and not yet taken, past which a read-ahead adds no
/// guesses and opens no second lane, in batches' allowances. What the walk
/// asks for itself is still read. Under two, a walk of wide changesets
/// (which holds about a batch it has not reached yet whenever it asks again)
/// was down to one lane and waited for each round trip alone.
const HELD_BATCHES: usize = 3;

/// Guesses the walk already has, followed to their cached parents, past
/// which one call stops filling. Each is followed once, so a warm stretch
/// costs no more in all, but one call does not walk all of it without an
/// await.
const MAX_PASSED: usize = 4 * MAX_BATCH;

#[cfg(not(test))]
fn batch_bytes() -> usize {
    BATCH_BYTES
}

#[cfg(test)]
thread_local! {
    /// [`BATCH_BYTES`] for the read-aheads a test makes on this thread.
    static TEST_BATCH_BYTES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(BATCH_BYTES) };
}

#[cfg(test)]
fn batch_bytes() -> usize {
    TEST_BATCH_BYTES.with(|b| b.get())
}

/// Sets [`TEST_BATCH_BYTES`] on this thread until dropped, so a test that
/// fails leaves the next test on the thread the usual allowance.
#[cfg(test)]
pub(crate) struct TestBatchBytes(usize);

#[cfg(test)]
impl TestBatchBytes {
    pub(crate) fn set(bytes: usize) -> Self {
        TestBatchBytes(TEST_BATCH_BYTES.with(|b| b.replace(bytes)))
    }
}

#[cfg(test)]
impl Drop for TestBatchBytes {
    fn drop(&mut self) {
        TEST_BATCH_BYTES.with(|b| b.set(self.0));
    }
}

enum State {
    /// Named by a fetched changeset, not yet asked for; with its generation
    /// if a skiplist gave it.
    Guessed(Option<u64>),
    /// Asked for; what the store had, until the walk takes it.
    Asked(Ahead),
}

#[derive(Default)]
struct Ahead {
    cs: Option<Changeset>,
    generation: Option<u64>,
    root: Option<Hash>,
    /// The walk has taken this changeset.
    taken: bool,
    /// What `cs` holds, counted in [`ReadAhead::held`] until taken.
    size: usize,
}

pub(crate) struct ReadAhead {
    roots: bool,
    /// What one batch's changesets may hold ([`BATCH_BYTES`]).
    batch: usize,
    /// The walk only goes down: a changeset held above where it is now
    /// will not be taken.
    down: bool,
    known: HashMap<ChangesetId, State, crate::repo::ByKey>,
    /// Guesses not yet asked for, newest (best estimate) first.
    guesses: BinaryHeap<(u64, ChangesetId)>,
    /// Changesets asked for and not yet taken by the walk.
    waiting: usize,
    /// What the changesets read and not yet taken hold.
    held: usize,
    /// What a changeset read so far held, on average; 0 before the first.
    per: usize,
    /// Changesets read and held with their generations, lowest first; some
    /// may have been taken or let go since.
    low: BinaryHeap<std::cmp::Reverse<(u64, ChangesetId)>>,
    /// The same, highest first, for a walk that only goes down.
    high: BinaryHeap<(u64, ChangesetId)>,
    /// Changesets let go, by the generation the walk must be down to before
    /// they are guessed again, then their own; highest first.
    later: BinaryHeap<(u64, u64, ChangesetId)>,
    /// Changesets let go once, which are not let go again.
    once: HashSet<ChangesetId, crate::repo::ByKey>,
    /// What `once` kept when last pruned.
    once_kept: usize,
}

impl ReadAhead {
    /// `roots`: also read root trees, for walks that report them.
    pub(crate) fn new(roots: bool) -> Self {
        ReadAhead {
            roots,
            batch: batch_bytes(),
            down: false,
            known: HashMap::default(),
            guesses: BinaryHeap::new(),
            waiting: 0,
            held: 0,
            per: 0,
            low: BinaryHeap::new(),
            high: BinaryHeap::new(),
            later: BinaryHeap::new(),
            once: HashSet::default(),
            once_kept: 0,
        }
    }

    /// For a walk whose `at` never rises: what is held above it is let go.
    pub(crate) fn walking_down(mut self) -> Self {
        self.down = true;
        self
    }

    /// What held stops the guessing.
    fn limit(&self) -> usize {
        HELD_BATCHES * self.batch
    }

    /// Make sure `ids` have been asked for. If any has not, read a batch of
    /// them plus the best guesses, up to `want` changesets (the number the
    /// walk still expects to visit) or [`MAX_BATCH`].
    ///
    /// `at` is the generation the walk has reached, or `u64::MAX` if that is
    /// not known (then nothing is let go). A changeset of generation
    /// `at - want` or below cannot be among the next `want` visited: the
    /// longest chain below the walk's newest pending changeset has one
    /// unvisited ancestor at every generation in between. Guesses that low
    /// wait for a later batch, and so do those lower than what the
    /// read-ahead can hold at the widths read so far would reach. `ids`
    /// are read whatever their generation: a walk that needs only the
    /// generation of one it knows does not ask for it.
    pub(crate) async fn ensure(&mut self, repo: &Repo, ids: &[ChangesetId], at: u64, want: usize) {
        self.ensure_skipping(repo, ids, at, want, |_| false).await
    }

    /// [`ReadAhead::ensure`], leaving out guesses for which `skip` says the
    /// walk already has what it needs.
    pub(crate) async fn ensure_skipping(
        &mut self,
        repo: &Repo,
        ids: &[ChangesetId],
        at: u64,
        want: usize,
        skip: impl Fn(ChangesetId) -> bool,
    ) {
        if self.down && at != u64::MAX {
            self.drop_above(at);
        }
        // How far below the walk a read-ahead reaches: what the walk will
        // visit, and no more than it can hold while there is still room for
        // a batch, at the widths read so far.
        let reach = match self.per {
            0 => want,
            per => ((self.limit() - self.batch) / per).min(want),
        };
        let reach = u64::try_from(reach.max(1)).unwrap_or(u64::MAX);
        let floor = at.saturating_sub(reach);
        let (mut batch, mut gens, mut ests) = (Vec::new(), Vec::new(), Vec::new());
        for &id in ids {
            if let Some(g) = self.ask(repo, id) {
                batch.push(id);
                gens.push(g);
                ests.push(g.unwrap_or(at));
            }
        }
        if batch.is_empty() {
            return;
        }
        if at != u64::MAX {
            self.let_go(at, floor, reach);
            while let Some(&(due, g, id)) = self.later.peek() {
                if due < at {
                    break;
                }
                self.later.pop();
                if let Some(State::Guessed(_)) = self.known.get(&id) {
                    self.guesses.push((g, id));
                }
            }
        }
        self.tidy();
        // As many as fit a batch's bytes at the widths read so far, so the
        // lanes ask for consecutive guesses rather than each leaving a
        // tail behind the next one's.
        let fit = match self.per {
            0 => MAX_BATCH,
            per => self.batch / per + 1,
        };
        let window = want.clamp(1, MAX_BATCH).min(fit);
        // A second lane only while there is room for guesses.
        let lanes = match self.held < self.limit() {
            true => want.div_ceil(MAX_BATCH).clamp(1, MAX_LANES),
            false => 1,
        };
        // No guesses once that much is held: the walk takes what it has
        // first.
        let guessing = self.held < self.limit();
        let mut batches = vec![(batch, gens, ests)];
        // Room for the extra batches: what the walk expects to visit, less
        // what it has been given and not reached. The generation floor alone
        // admits several times `want` changesets where branches run side by
        // side.
        let mut room = 0usize;
        let mut passed = 0usize;
        'fill: loop {
            let first = batches.len() == 1;
            let (batch, gens, ests) = batches.last_mut().expect("one batch at least");
            while guessing && batch.len() < window && (first || room > 0) {
                match self.guesses.peek() {
                    Some(&(g, _)) if g > floor => {}
                    _ => break 'fill,
                }
                let (estimate, id) = self.guesses.pop().expect("peeked");
                let exact = self.known_generation(repo, id);
                if self.down && exact.is_some_and(|g| g > at) {
                    // Passed: the walk reached what lies below it by its
                    // own parents, and asks for those it lacks. An estimate
                    // may be too high, so only an exact generation counts.
                    self.once.remove(&id);
                    continue;
                }
                if skip(id) {
                    // Not read, but what lies below it still is, up to
                    // `MAX_PASSED` a call: a walk that does not only go down
                    // may have left a guess above a warm stretch.
                    passed += 1;
                    if passed > MAX_PASSED {
                        self.guesses.push((estimate, id));
                        break 'fill;
                    }
                    self.once.remove(&id);
                    self.guess_cached_parents(repo, id, exact);
                    continue;
                }
                if let Some(g) = self.ask(repo, id) {
                    batch.push(id);
                    gens.push(g);
                    ests.push(estimate);
                    room = room.saturating_sub(usize::from(!first));
                }
            }
            if first {
                room = want.saturating_sub(self.waiting);
            }
            if batches.len() == lanes || room == 0 {
                break;
            }
            batches.push((Vec::new(), Vec::new(), Vec::new()));
        }
        batches.retain(|(batch, _, _)| !batch.is_empty());
        let (roots, budget) = (self.roots, self.batch);
        if let [_] = batches[..] {
            let (batch, gens, ests) = batches.pop().expect("one batch");
            let read = read_batch(repo.clone(), batch, gens, ests, roots, budget).await;
            self.apply(repo, read, window);
            return;
        }
        // Each batch on its own task, so that decoding the answers, which
        // costs about as much as waiting for them, runs on several threads.
        let tasks: Vec<_> = batches
            .into_iter()
            .map(|(batch, gens, ests)| {
                // In the reader's metadata lane: a land leader's prefetch
                // stays on its reserved pool (ADR 0067).
                tokio::spawn(leep_core::lane::inherit(crate::read_stats::inherit(
                    read_batch(repo.clone(), batch, gens, ests, roots, budget),
                )))
            })
            .collect();
        for task in tasks {
            // A batch whose task failed only loses its read-ahead, like a
            // failed read: its items are read singly.
            if let Ok(read) = task.await {
                self.apply(repo, read, window * lanes);
            }
        }
    }

    /// Let go of held changesets, lowest first, to be guessed again only
    /// once the walk is within half the distance it was from them and
    /// within the reach then, and never let go again; so each is answered
    /// at most twice, and a reach that grows again after wide changesets
    /// does not bring it back early. While all but a batch's room of the limit is
    /// held, those below `floor` go: a second parent from an old branch is
    /// read with its merge, long before the walk gets down to it, and enough
    /// of them stopped the guessing, and the walk read one changeset per
    /// round trip until it reached them. Once the limit is held, those
    /// within reach go too, until a batch fits: the walk asks for the parent
    /// of each open branch whose generation it does not know, whatever is
    /// held, and branches side by side otherwise held the read-ahead at the
    /// limit with one read per step.
    fn let_go(&mut self, at: u64, floor: u64, reach: u64) {
        let full = self.held >= self.limit();
        while self.held >= self.limit() - self.batch {
            let Some(&std::cmp::Reverse((g, id))) = self.low.peek() else {
                return;
            };
            if g >= floor && !full {
                return;
            }
            self.low.pop();
            if self.once.contains(&id) {
                continue;
            }
            let Some(state) = self.known.get_mut(&id) else {
                continue;
            };
            let State::Asked(a) = state else {
                continue;
            };
            if a.taken || a.cs.is_none() {
                continue;
            }
            self.held -= a.size;
            self.waiting -= 1;
            *state = State::Guessed(Some(g));
            self.once.insert(id);
            let near = reach.min(at.saturating_sub(g) / 2);
            self.later.push((g.saturating_add(near), g, id));
        }
    }

    /// Let go of what is held above `at`, which a walk that only goes down
    /// has passed: a second parent it reached by another way, or one it
    /// had from another cache.
    fn drop_above(&mut self, at: u64) {
        while let Some(&(g, id)) = self.high.peek() {
            if g <= at {
                return;
            }
            self.high.pop();
            self.release(id);
        }
    }

    /// Forget the order entries of changesets no longer held, and the
    /// let-go marks of those the walk has taken, once they outnumber those
    /// waiting: a long walk would otherwise keep one for every changeset it
    /// read or let go.
    fn tidy(&mut self) {
        let most = 4 * self.waiting + 256;
        let known = &self.known;
        let held = |id: &ChangesetId| matches!(known.get(id), Some(State::Asked(a)) if !a.taken && a.cs.is_some());
        if self.low.len() + self.high.len() > most {
            self.low.retain(|std::cmp::Reverse((_, id))| held(id));
            self.high.retain(|(_, id)| held(id));
        }
        // Not again before it has doubled: many may still be open.
        if self.once.len() > most.max(2 * self.once_kept) {
            // Let go and not read again yet, or read again and held: either
            // may still come up in `let_go`.
            let open = |id: &ChangesetId| match known.get(id) {
                Some(State::Guessed(_)) => true,
                Some(State::Asked(a)) => !a.taken,
                None => false,
            };
            self.once.retain(open);
            self.once_kept = self.once.len();
        }
    }

    /// Mark `id` asked for, and return the generation a skiplist or the
    /// ancestry cache already gave, which is not read again; `None` if it was
    /// asked for before.
    fn ask(&mut self, repo: &Repo, id: ChangesetId) -> Option<Option<u64>> {
        let state = self.known.entry(id).or_insert(State::Guessed(None));
        let known = match state {
            State::Asked(_) => return None,
            State::Guessed(g) => *g,
        };
        *state = State::Asked(Ahead::default());
        self.waiting += 1;
        let generation = known.or_else(|| repo.cached_generation(id));
        self.guess_cached_parents(repo, id, generation);
        Some(generation)
    }

    /// Parents this process has already read need no skiplist to be
    /// guessed: on a warm server a whole window is asked in one batch.
    fn guess_cached_parents(&mut self, repo: &Repo, id: ChangesetId, generation: Option<u64>) {
        if let Some(parents) = repo.cached_parents(id) {
            let below = generation.map_or(0, |g| g.saturating_sub(1));
            for &p in parents.iter() {
                let exact = repo.cached_generation(p);
                self.guess(exact.unwrap_or(below), exact, p);
            }
        }
    }

    /// Record what [`read_batch`] got, and queue what it names: the parents
    /// of each changeset, and its skiplist's ancestors up to `reach` steps.
    fn apply(&mut self, repo: &Repo, read: Read, reach: usize) {
        let Read {
            batch,
            gens,
            ests,
            css,
            roots,
            skips,
        } = read;
        // Changesets past where the read stopped wait for a later batch.
        let answered = css.as_ref().map_or(batch.len(), Vec::len);
        let mut css = css.map(|v| v.into_iter());
        let mut remember = Vec::with_capacity(batch.len());
        for (i, id) in batch.iter().enumerate() {
            let cs = css.as_mut().and_then(|it| it.next()).flatten();
            let generation = gens[i];
            if i >= answered {
                self.waiting -= 1;
                self.known.insert(*id, State::Guessed(generation));
                self.guesses.push((ests[i], *id));
            }
            let root = roots
                .as_ref()
                .and_then(|v| v[i].as_deref())
                .and_then(|b| decode_hash(b).ok());
            // Kept for later walks, as `Repo` keeps what it reads singly.
            remember.push(RememberedRead {
                id: *id,
                parents: cs.as_ref().map(|cs| cs.parents.as_slice().into()),
                generation,
                root,
            });
            let root = root.or_else(|| self.roots.then(|| repo.cached_root(*id)).flatten());
            if let Some(cs) = &cs {
                let below = generation.map_or(0, |g| g.saturating_sub(1));
                for &p in &cs.parents {
                    self.guess(below, None, p);
                }
            }
            // Entry k is 2^k steps up; farther ones are guessed again from
            // nearer changesets' skiplists once the walk gets there.
            if let Some(list) = skips
                .as_ref()
                .and_then(|v| v[i].as_deref())
                .and_then(|b| Skiplist::decode_of(*id, b).ok())
            {
                for (k, e) in list.iter().enumerate() {
                    if (1usize << k.min(63)) > reach {
                        break;
                    }
                    remember.push(RememberedRead {
                        id: e.id,
                        parents: None,
                        generation: Some(e.generation),
                        root: None,
                    });
                    self.guess(e.generation, Some(e.generation), e.id);
                }
            }
            if let Some(State::Asked(a)) = self.known.get_mut(id) {
                let size = cs.as_ref().map_or(0, leep_core::heap_size::changeset_held);
                if size > 0 {
                    self.per = match self.per {
                        0 => size,
                        per => (3 * per + size) / 4,
                    };
                }
                self.held += size;
                if let (true, Some(g)) = (size > 0, generation) {
                    self.low.push(std::cmp::Reverse((g, *id)));
                    if self.down {
                        self.high.push((g, *id));
                    }
                }
                *a = Ahead {
                    cs,
                    generation,
                    root,
                    taken: false,
                    size,
                };
            }
        }
        repo.remember_read(remember);
    }

    /// Queue `id` at `estimate`; `exact` is its generation when known.
    fn guess(&mut self, estimate: u64, exact: Option<u64>, id: ChangesetId) {
        match self.known.entry(id) {
            Entry::Vacant(e) => {
                e.insert(State::Guessed(exact));
                self.guesses.push((estimate, id));
            }
            Entry::Occupied(mut e) => {
                if let (State::Guessed(g @ None), Some(_)) = (e.get_mut(), exact) {
                    *g = exact;
                }
            }
        }
    }

    /// What the changesets read and not yet taken hold.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.held
    }

    /// Generation of `id`, read ahead or else by [`Repo::generation`].
    pub(crate) async fn generation(&mut self, repo: &Repo, id: ChangesetId) -> Result<u64> {
        let g = match self.known_generation(repo, id) {
            Some(g) => g,
            None => repo.generation(id).await?,
        };
        self.found_generation(id, g);
        Ok(g)
    }

    /// `id`'s generation, found after its batch was read without one (it
    /// had no row yet): held, it is ordered with the rest, to be let go
    /// like them.
    pub(crate) fn found_generation(&mut self, id: ChangesetId, g: u64) {
        if let Some(State::Asked(a)) = self.known.get_mut(&id) {
            if a.generation.is_some() {
                return;
            }
            a.generation = Some(g);
            if !a.taken && a.size > 0 {
                self.low.push(std::cmp::Reverse((g, id)));
                if self.down {
                    self.high.push((g, id));
                }
            }
        }
    }

    /// Generation of `id` without a read: read ahead, named by a skiplist
    /// (which `ask` would use without reading it either) or in the
    /// ancestry cache.
    pub(crate) fn known_generation(&self, repo: &Repo, id: ChangesetId) -> Option<u64> {
        match self.known.get(&id) {
            Some(State::Asked(Ahead {
                generation: Some(g),
                ..
            }))
            | Some(State::Guessed(Some(g))) => Some(*g),
            _ => repo.cached_generation(id),
        }
    }

    /// Let go of what was read ahead for `id`, for a walk that has what it
    /// needs of it from elsewhere, so it no longer counts as held. A guess
    /// stays a guess.
    pub(crate) fn release(&mut self, id: ChangesetId) {
        if let Some(State::Asked(_)) = self.known.get(&id) {
            let _ = self.take(id);
        }
    }

    /// The changeset `id` and its root tree if read ahead, consuming them;
    /// each changeset is visited once.
    pub(crate) fn take(&mut self, id: ChangesetId) -> (Option<Changeset>, Option<Hash>) {
        match self.known.get_mut(&id) {
            Some(State::Asked(a)) => {
                let was = std::mem::take(a);
                if !was.taken {
                    self.waiting -= 1;
                }
                self.held -= was.size;
                a.taken = true;
                (was.cs, was.root)
            }
            // Guessed but left past where a read stopped: the walk reads it
            // itself, so it is not asked for again.
            Some(state @ State::Guessed(_)) => {
                // A generation a skiplist gave stays known.
                let generation = match state {
                    State::Guessed(g) => *g,
                    State::Asked(_) => None,
                };
                *state = State::Asked(Ahead {
                    generation,
                    taken: true,
                    ..Ahead::default()
                });
                (None, None)
            }
            None => (None, None),
        }
    }
}

/// One batch as the store answered it; a failed or malformed answer of a kind
/// is `None`, and the walk reads those items singly.
struct Read {
    batch: Vec<ChangesetId>,
    gens: Vec<Option<u64>>,
    /// Where each was queued, to queue those the read did not reach again.
    ests: Vec<u64>,
    css: Option<Vec<Option<Changeset>>>,
    roots: Option<Vec<Option<bytes::Bytes>>>,
    skips: Option<Vec<Option<bytes::Bytes>>>,
}

/// Read `batch`'s changesets up to `budget` bytes, the generations `gens`
/// lacks, root trees (with `want_roots`) and skiplists, one batched call of
/// each kind, together.
async fn read_batch(
    repo: Repo,
    batch: Vec<ChangesetId>,
    mut gens: Vec<Option<u64>>,
    ests: Vec<u64>,
    want_roots: bool,
    budget: usize,
) -> Read {
    let meta = repo.meta();
    let n = batch.len();
    let unknown: Vec<usize> = (0..n).filter(|&i| gens[i].is_none()).collect();
    // Root trees this process holds are not read again, nor the skiplists
    // of changesets whose parents it holds: those parents are guessed
    // without them (see `ReadAhead::ask`).
    let no_root: Vec<usize> = if want_roots {
        (0..n)
            .filter(|&i| repo.cached_root(batch[i]).is_none())
            .collect()
    } else {
        Vec::new()
    };
    let no_parents: Vec<usize> = (0..n)
        .filter(|&i| repo.cached_parents(batch[i]).is_none())
        .collect();
    let keys_of = |at: &[usize]| -> Vec<Hash> { at.iter().map(|&i| batch[i].0).collect() };
    let (gen_keys, root_keys, skip_keys) =
        (keys_of(&unknown), keys_of(&no_root), keys_of(&no_parents));
    let calls = 1 + [&gen_keys, &root_keys, &skip_keys]
        .iter()
        .filter(|k| !k.is_empty())
        .count() as u64;
    let many = |kind: &'static str, keys: &[Hash]| {
        let (meta, keys) = (meta.clone(), keys.to_vec());
        async move {
            if keys.is_empty() {
                Ok(Vec::new())
            } else {
                meta.get_derived_many(kind, &keys).await
            }
        }
    };
    let (css, read, roots, skips) = crate::read_stats::round(calls, async {
        tokio::join!(
            meta.get_changesets_within(&batch, budget),
            many(Generation::NAME, &gen_keys),
            many(RootTree::NAME, &root_keys),
            many(Skiplist::NAME, &skip_keys),
        )
    })
    .await;
    for (&i, v) in unknown
        .iter()
        .zip(slot(read, unknown.len()).unwrap_or_default())
    {
        gens[i] = v.as_deref().and_then(|b| decode_u64(b).ok());
    }
    Read {
        css: css.ok().filter(|v| !v.is_empty() && v.len() <= n),
        roots: want_roots.then(|| spread(roots, &no_root, n)).flatten(),
        skips: spread(skips, &no_parents, n),
        batch,
        gens,
        ests,
    }
}

/// The answer to a read of the keys at positions `at` of an `n`-key batch,
/// one slot per batch position (`None` where not asked); `None` if the
/// read failed.
fn spread<T>(r: Result<Vec<Option<T>>>, at: &[usize], n: usize) -> Option<Vec<Option<T>>> {
    let got = slot(r, at.len())?;
    let mut out: Vec<Option<T>> = std::iter::repeat_with(|| None).take(n).collect();
    for (&i, v) in at.iter().zip(got) {
        out[i] = v;
    }
    Some(out)
}

/// A batch answer, or `None` if it failed or has the wrong number of slots.
fn slot<T>(r: Result<Vec<T>>, n: usize) -> Option<Vec<T>> {
    r.ok().filter(|v| v.len() == n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::derived::{DerivedKind, Generation, Skiplist};

    /// A changeset read before its generation has a row is held unordered;
    /// once the walk finds its generation it is ordered with the rest, so
    /// it can be let go like them.
    #[tokio::test]
    async fn a_generation_found_after_the_read_orders_what_is_held() {
        let r = crate::tests::repo();
        let a = crate::tests::commit(&r, &[], &[("f", Some("a"))], "a").await;
        let b = crate::tests::commit(&r, &[a], &[("f", Some("b"))], "b").await;
        for kind in [Generation::NAME, Skiplist::NAME] {
            r.meta().delete_derived_kind(kind).await.unwrap();
        }
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        let mut ahead = ReadAhead::new(false).walking_down();
        ahead.ensure(&cold, &[b], u64::MAX, 1).await;
        assert!(ahead.held() > 0, "read ahead");
        assert!(ahead.low.is_empty() && ahead.high.is_empty());
        let g = ahead.generation(&cold, b).await.unwrap();
        assert_eq!(ahead.low.peek(), Some(&std::cmp::Reverse((g, b))));
        assert_eq!(ahead.high.peek(), Some(&(g, b)));
        // Once taken it is no longer held, and finding it again adds nothing.
        let _ = ahead.take(b);
        ahead.found_generation(b, g);
        assert_eq!(ahead.low.len(), 1);
    }

    /// A chain whose upper part this process keeps (parents and
    /// generations) and whose lower part it does not; the ids oldest first,
    /// with their generations.
    async fn warm_above_cold(n: usize, cold_below: usize) -> (Repo, Vec<(ChangesetId, u64)>) {
        let r = crate::tests::repo();
        let mut chain: Vec<ChangesetId> = Vec::new();
        for k in 0..n {
            let ps: Vec<ChangesetId> = chain.last().copied().into_iter().collect();
            let body = format!("c {k}");
            chain.push(crate::tests::commit(&r, &ps, &[("f", Some(&*body))], &body).await);
        }
        let mut out = Vec::with_capacity(n);
        for &id in &chain {
            out.push((id, r.generation(id).await.unwrap()));
        }
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        for (k, &(id, g)) in out.iter().enumerate().skip(cold_below) {
            let parents: Vec<ChangesetId> = chain[..k].last().copied().into_iter().collect();
            cold.remember_parents(id, parents.into());
            cold.remember_generation(id, g);
        }
        (cold, out)
    }

    fn kept(repo: &Repo, id: ChangesetId) -> bool {
        repo.cached_parents(id).is_some() && repo.cached_generation(id).is_some()
    }

    /// A walk that misses at the top of a warm stretch, passes the stretch
    /// without a fill and misses again below it does not follow the guess
    /// left at the top through the stretch: a walk that only goes down
    /// drops a guess it has passed. One that does not only go down follows
    /// at most [`MAX_PASSED`] of them a call.
    #[tokio::test]
    async fn a_warm_stretch_passed_without_a_fill_is_not_walked_again() {
        let (n, cold_below) = (3000, 500);
        for down in [true, false] {
            let (cold, chain) = warm_above_cold(n, cold_below).await;
            let skip = |id| kept(&cold, id);
            let mut ahead = match down {
                true => ReadAhead::new(false).walking_down(),
                false => ReadAhead::new(false),
            };
            let (tip, top) = chain[n - 1];
            ahead
                .ensure_skipping(&cold, &[tip], top, MAX_BATCH, skip)
                .await;
            // What the first fill did not reach and the walk passes from
            // its cache.
            let stretch = &chain[cold_below..n - MAX_BATCH];
            let known = |ahead: &ReadAhead| {
                stretch
                    .iter()
                    .filter(|(id, _)| ahead.known.contains_key(id))
                    .count()
            };
            assert_eq!(known(&ahead), 1, "a guess is left at the floor");
            let (miss, _) = chain[cold_below - 1];
            let (_, at) = chain[cold_below];
            ahead
                .ensure_skipping(&cold, &[miss], at, MAX_BATCH, skip)
                .await;
            let followed = known(&ahead) - 1;
            match down {
                true => assert_eq!(followed, 0, "followed going down"),
                false => assert_eq!(followed, MAX_PASSED, "followed in any order"),
            }
        }
    }
}

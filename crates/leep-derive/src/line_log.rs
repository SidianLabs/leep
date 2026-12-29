//! The history of a range of lines (`leep log -L`, ADR 0144): the changesets
//! that changed lines `start..=end` of a file, newest first, each with the
//! range's text before and after.
//!
//! It reuses blame's graph of the file's versions ([`Repo::blame_graph`],
//! with its renames, merges and bounds), and goes down it by generation with
//! the line ranges still followed at each version, so a version reached by
//! two lines of history (a merge and the fork below it) is diffed once, with
//! both lines' ranges. A page stops at a bound on entries, bytes read, time
//! and answer size, after at least one version, and its cursor holds the
//! versions still open. The cursor is checked like a new request: each
//! version it names must be in this file's graph and readable by the caller.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use leep_core::api::{LineLogEntry, LineLogResponse, LineLogStop, LineRange};
use leep_core::{ChangesetId, Error, RepoPath, Result};
use serde::{Deserialize, Serialize};
use similar::DiffTag;

use crate::blame::{diff_pairs, split_lines, Cuts, Ops, HEAD_STEPS, MIN_STRETCH_SPAN};
use crate::blame_follow::{Graph, FOLLOW_WALKS};
use crate::cursor::{self, CursorKind, Fingerprint};
use crate::reads::{may_read, ReadAt};
use crate::Repo;

/// Entries a page holds when the request names no `limit`.
pub const DEFAULT_LIMIT: usize = 100;
/// Most entries a page holds; a larger `limit` is lowered to it.
pub const MAX_LIMIT: usize = 1000;
/// File bytes a page reads before it stops. Every page builds the graph again
/// and reads the versions it diffs, so this bounds a page's reads whatever
/// the cursor says.
const MAX_BYTES_READ: u64 = 64 << 20;
/// Time a page takes before it stops, measured between versions.
const MAX_TIME: Duration = Duration::from_secs(5);
/// Bytes of range text a page holds, as JSON sends it: an entry that would
/// pass it waits for the next page, unless it is the page's first.
const MAX_ANSWER_BYTES: usize = 4 << 20;
/// Most lines one entry carries, both sides together, and most bytes as
/// JSON sends them (escapes included). A larger entry carries its numbers
/// without the text ([`LineLogEntry::text_omitted`]).
pub const MAX_ENTRY_LINES: usize = 10_000;
pub const MAX_ENTRY_BYTES: usize = 1 << 20;
/// Largest version diffed, in bytes and in lines; a larger one ends its line
/// with a `too_large` stop. The lines bound the diff's memory, which grows
/// with lines, not bytes (about 70 bytes a line of both versions).
pub const MAX_VERSION_BYTES: u64 = 16 << 20;
pub const MAX_VERSION_LINES: usize = 1_000_000;
/// Most parents of one version read and followed, first parent first; the
/// rest end with a `too_many_parents` stop. With [`MAX_VERSION_BYTES`] it
/// bounds what a page's first version, which always completes, can read.
pub const MAX_PARENTS: usize = 4;
/// Most versions open at once (lines of history still followed). Past it a
/// line ends with a `too_many_lines` stop. Also what keeps a cursor short.
pub const MAX_OPEN: usize = 64;
/// Most separate ranges one open version follows.
pub const MAX_SPANS: usize = 16;

/// Why a line of history ended before the file's creation.
pub mod stops {
    /// A version is not UTF-8.
    pub const NOT_TEXT: &str = "not_text";
    /// A version is larger than [`super::MAX_VERSION_BYTES`] or has more
    /// than [`super::MAX_VERSION_LINES`] lines.
    pub const TOO_LARGE: &str = "too_large";
    /// Blame's walk bound cut a merge or rename of this version.
    pub const WALK_LIMIT: &str = "walk_limit";
    /// More than [`super::MAX_OPEN`] versions, or [`super::MAX_SPANS`]
    /// ranges in one, were open.
    pub const TOO_MANY_LINES: &str = "too_many_lines";
    /// A parent past [`super::MAX_PARENTS`] of a merge.
    pub const TOO_MANY_PARENTS: &str = "too_many_parents";
}

/// What a line log asks for, besides the changeset.
pub struct LineLogQuery<'a> {
    pub path: &'a RepoPath,
    /// First line, from 1.
    pub start: u32,
    /// Last line, inclusive.
    pub end: u32,
    pub limit: Option<usize>,
    pub cursor: Option<&'a str>,
    /// Who asks, for [`may_read`].
    pub principal: Option<&'a str>,
}

/// The query a cursor is bound to.
#[derive(Serialize)]
struct Bound<'a> {
    id: ChangesetId,
    path: &'a str,
    start: u32,
    end: u32,
}

/// A cursor's body: the open versions, with their paths listed once.
#[derive(Serialize, Deserialize)]
struct Resume {
    paths: Vec<String>,
    open: Vec<Open>,
}

/// One open version: a changeset, an index into [`Resume::paths`], and the
/// ranges followed there as 0-based half-open line spans.
#[derive(Serialize, Deserialize)]
struct Open {
    cs: ChangesetId,
    path: u32,
    spans: Vec<(u32, u32)>,
}

/// Zero the line log metrics so they are listed before the first page.
pub fn register_metrics() {
    metrics::counter!("leep_line_log_pages_total").increment(0);
    metrics::counter!("leep_line_log_versions_total").increment(0);
    metrics::counter!("leep_line_log_bytes_read_total").increment(0);
    for end in ["done", "entries", "bytes", "time", "answer"] {
        metrics::counter!("leep_line_log_page_ends_total", "end" => end).increment(0);
    }
    for reason in [
        stops::NOT_TEXT,
        stops::TOO_LARGE,
        stops::WALK_LIMIT,
        stops::TOO_MANY_LINES,
        stops::TOO_MANY_PARENTS,
    ] {
        metrics::counter!("leep_line_log_stops_total", "reason" => reason).increment(0);
    }
}

/// Spans sorted, with overlapping and touching ones joined.
fn union(mut spans: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    spans.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(spans.len());
    for (s, e) in spans {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// The span `s..e` of a version through `ops`, its diff against a parent:
/// whether the diff touches it (a change in it, or lines deleted inside it),
/// and the lines it comes from in the parent, if any. A span that starts or
/// ends in a replaced block takes the whole block.
pub(crate) fn map_span(ops: &Ops, s: usize, e: usize) -> Mapped {
    let mut changed = false;
    let (mut from, mut to) = (None, None);
    for (tag, old, new) in ops {
        if *tag != DiffTag::Equal
            && ((new.start < e && new.end > s)
                || (*tag == DiffTag::Delete && new.start > s && new.start < e))
        {
            changed = true;
        }
        if new.start <= s && s < new.end {
            from = Some(match tag {
                DiffTag::Equal => old.start + (s - new.start),
                _ => old.start,
            });
        }
        if new.start < e && e <= new.end {
            to = Some(match tag {
                DiffTag::Equal => old.start + (e - new.start),
                DiffTag::Replace => old.end,
                _ => old.start,
            });
        }
    }
    let mapped = match (from, to) {
        (Some(a), Some(b)) if b > a => Some((a, b)),
        _ => None,
    };
    (changed, mapped)
}

/// `ops` with each run of changes between kept lines as one block, as a
/// hunk of `diff -U0` is: a deletion next to an insertion is a replacement,
/// so a range in the inserted lines comes from the deleted ones.
pub(crate) fn hunks(ops: &Ops) -> Ops {
    let mut out: Ops = Vec::with_capacity(ops.len());
    for (tag, old, new) in ops {
        if *tag != DiffTag::Equal {
            if let Some((last, o, n)) = out.last_mut() {
                if *last != DiffTag::Equal {
                    o.end = old.end;
                    n.end = new.end;
                    *last = match (o.start == o.end, n.start == n.end) {
                        (true, _) => DiffTag::Insert,
                        (_, true) => DiffTag::Delete,
                        _ => DiffTag::Replace,
                    };
                    continue;
                }
            }
        }
        out.push((*tag, old.clone(), new.clone()));
    }
    out
}

/// A span through one diff: whether it changed, and the parent lines it
/// comes from ([`map_span`]).
type Mapped = (bool, Option<(usize, usize)>);

/// A version's text, or why it is not read.
enum Text {
    Read(Arc<String>),
    Stop(&'static str),
    /// Reading it would pass the page's bound on bytes or time.
    Later(&'static str),
}

/// Lines of `text` as [`split_lines`] counts them.
fn line_count(text: &str) -> usize {
    let ends = text.bytes().filter(|&b| b == b'\n').count();
    ends + usize::from(!text.is_empty() && !text.ends_with('\n'))
}

/// Lines `s..e` of `text`.
fn lines_in(text: &str, s: usize, e: usize) -> impl Iterator<Item = &str> {
    split_lines(text).skip(s).take(e - s)
}

/// Bytes JSON takes to send `line` as an array element: the quotes, the
/// comma, and each byte or its escape.
fn sent(line: &str) -> usize {
    3 + line
        .bytes()
        .map(|b| match b {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
            0..=0x1f => 6,
            _ => 1,
        })
        .sum::<usize>()
}

/// One page's walk.
struct Walk<'a> {
    repo: &'a Repo,
    g: Graph,
    principal: Option<&'a str>,
    started: Instant,
    /// Open versions by (generation, node), newest popped first.
    order: BTreeSet<(u64, usize)>,
    spans: HashMap<usize, Vec<(u32, u32)>>,
    texts: HashMap<usize, Arc<String>>,
    bytes: u64,
    /// Bytes of range text the page's entries send.
    answer: usize,
    stops: Vec<LineLogStop>,
}

impl Walk<'_> {
    fn stop(&mut self, node: usize, reason: &'static str) {
        metrics::counter!("leep_line_log_stops_total", "reason" => reason).increment(1);
        let cs = self.g.nodes[node].cs;
        if !self
            .stops
            .iter()
            .any(|s| s.changeset == cs && s.reason == reason)
        {
            self.stops.push(LineLogStop {
                changeset: cs,
                reason: reason.to_string(),
            });
        }
    }

    fn readable(&self, node: usize) -> bool {
        let n = &self.g.nodes[node];
        may_read(
            self.principal,
            ReadAt::Changeset(n.cs),
            n.info.path.as_str(),
        )
    }

    /// Version `i`'s text, kept until its version is done with. Past the
    /// page's bounds it is not read (unless `must`, the page's first
    /// version), so a page reads at most [`MAX_BYTES_READ`] besides its
    /// first version and the asked one.
    async fn text(&mut self, i: usize, must: bool) -> Result<Text> {
        if let Some(t) = self.texts.get(&i) {
            return Ok(Text::Read(t.clone()));
        }
        let info = self.g.nodes[i].info.clone();
        if info.size > MAX_VERSION_BYTES {
            return Ok(Text::Stop(stops::TOO_LARGE));
        }
        if !must {
            if self.bytes + info.size > MAX_BYTES_READ {
                return Ok(Text::Later("bytes"));
            }
            if self.started.elapsed() >= MAX_TIME {
                return Ok(Text::Later("time"));
            }
        }
        let read = self.repo.texts_of(&[&info]).await?.pop().flatten();
        self.bytes += info.size;
        metrics::counter!("leep_line_log_bytes_read_total").increment(info.size);
        let Some(t) = read else {
            return Ok(Text::Stop(stops::NOT_TEXT));
        };
        if line_count(&t) > MAX_VERSION_LINES {
            return Ok(Text::Stop(stops::TOO_LARGE));
        }
        self.texts.insert(i, t.clone());
        Ok(Text::Read(t))
    }

    /// Follow `spans` into `node`: joined with what other lines follow there.
    fn open(&mut self, node: usize, spans: Vec<(u32, u32)>) {
        let fresh = !self.spans.contains_key(&node);
        if fresh && self.spans.len() >= MAX_OPEN {
            self.stop(node, stops::TOO_MANY_LINES);
            return;
        }
        let mut all = self.spans.remove(&node).unwrap_or_default();
        all.extend(spans);
        let mut all = union(all);
        if all.len() > MAX_SPANS {
            self.stop(node, stops::TOO_MANY_LINES);
            all.truncate(MAX_SPANS);
        }
        self.spans.insert(node, all);
        self.order.insert((self.g.nodes[node].generation, node));
    }
}

/// What one version's step came to.
enum Stepped {
    Done(Option<Box<LineLogEntry>>),
    /// Not taken: it would pass the page's bound on bytes, time or answer
    /// size (the label). The version stays open for the next page.
    Later(&'static str),
}

/// What a page did, for the tests.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PageStats {
    /// Versions whose step completed.
    pub(crate) visited: usize,
    /// File bytes read, the asked version's included.
    pub(crate) bytes: u64,
}

impl Repo {
    /// One page of the history of lines `q.start..=q.end` of `q.path` at
    /// `id` (ADR 0144).
    pub async fn line_log(&self, id: ChangesetId, q: &LineLogQuery<'_>) -> Result<LineLogResponse> {
        Ok(self.line_log_page(id, q).await?.0)
    }

    pub(crate) async fn line_log_page(
        &self,
        id: ChangesetId,
        q: &LineLogQuery<'_>,
    ) -> Result<(LineLogResponse, PageStats)> {
        let _running = self.read_load.enter();
        let started = Instant::now();
        let limit = match q.limit {
            Some(0) => return Err(Error::Invalid("limit must be at least 1".into())),
            Some(n) => n.min(MAX_LIMIT),
            None => DEFAULT_LIMIT,
        };
        if q.start == 0 || q.end < q.start {
            return Err(Error::Invalid(format!(
                "bad line range {},{}: lines count from 1 and the end is not before the start",
                q.start, q.end
            )));
        }
        let missing = || Error::NotFound(format!("file {} at {id}", q.path));
        if !may_read(q.principal, ReadAt::Changeset(id), q.path.as_str()) {
            return Err(missing());
        }
        let tip = self.lookup_file(id, q.path).await?.ok_or_else(missing)?;
        if tip.size > MAX_VERSION_BYTES {
            return Err(Error::Invalid(format!(
                "{} is larger than {} MiB at {id}",
                q.path,
                MAX_VERSION_BYTES >> 20
            )));
        }
        let top_text = self
            .texts_of(&[&tip])
            .await?
            .pop()
            .flatten()
            .ok_or_else(|| Error::Invalid(format!("{} is not text at {id}", q.path)))?;
        let lines = line_count(&top_text);
        if lines > MAX_VERSION_LINES {
            return Err(Error::Invalid(format!(
                "{} has more than {MAX_VERSION_LINES} lines at {id}",
                q.path
            )));
        }
        if q.end as usize > lines {
            return Err(Error::Invalid(format!(
                "line {} is past the end of {}, which has {lines} lines at {id}",
                q.end, q.path
            )));
        }
        let fp = Fingerprint::of(
            CursorKind::LineLog,
            &Bound {
                id,
                path: q.path.as_str(),
                start: q.start,
                end: q.end,
            },
        );
        let resume = match q.cursor {
            Some(text) => Some(cursor::decode::<Resume>(text, CursorKind::LineLog, fp)?),
            None => None,
        };
        let cuts = Cuts {
            head: HEAD_STEPS,
            min_span: MIN_STRETCH_SPAN,
            linear_jumps: true,
        };
        let top_size = tip.size;
        let g = self
            .blame_graph(id, tip, q.path, Some(cuts), false, FOLLOW_WALKS)
            .await?;
        let top = g.top;
        // A page reserves what it may hold once, before it reads anything
        // more, and is refused rather than wait: it runs in its request,
        // holding a blame permit, and must neither fill the class while it
        // waits nor hold memory while it waits for more (ADR 0144).
        let need = page_estimate(&g, top_size.div_ceil(lines.max(1) as u64).max(1));
        let _weight = match &self.blame_memory {
            Some(mem) if need > crate::blame_follow::SMALL_REPLAY => {
                Some(mem.try_reserve(need).ok_or_else(|| {
                    mem.refusal("the blame memory budget has no room for this line log now")
                })?)
            }
            _ => None,
        };
        let mut w = Walk {
            repo: self,
            g,
            principal: q.principal,
            started,
            order: BTreeSet::new(),
            spans: HashMap::new(),
            texts: HashMap::new(),
            bytes: top_size,
            answer: 0,
            stops: Vec::new(),
        };
        metrics::counter!("leep_line_log_bytes_read_total").increment(top_size);
        w.texts.insert(top, top_text);
        match resume {
            None => w.open(top, vec![(q.start - 1, q.end)]),
            Some(r) => check_resume(&mut w, r)?,
        }
        metrics::counter!("leep_line_log_pages_total").increment(1);
        let mut entries: Vec<LineLogEntry> = Vec::new();
        let mut stats = PageStats::default();
        let mut ended: Option<&'static str> = None;
        while let Some(&(generation, i)) = w.order.last() {
            let first = stats.visited == 0;
            if !first {
                ended = if entries.len() >= limit {
                    Some("entries")
                } else if w.bytes >= MAX_BYTES_READ {
                    Some("bytes")
                } else if started.elapsed() >= MAX_TIME {
                    Some("time")
                } else if w.answer >= MAX_ANSWER_BYTES {
                    Some("answer")
                } else {
                    None
                };
                if ended.is_some() {
                    break;
                }
            }
            w.order.remove(&(generation, i));
            let spans = w.spans.remove(&i).unwrap_or_default();
            match step(&mut w, i, &spans, first).await? {
                Stepped::Done(entry) => {
                    stats.visited += 1;
                    metrics::counter!("leep_line_log_versions_total").increment(1);
                    entries.extend(entry.map(|e| *e));
                }
                Stepped::Later(why) => {
                    w.spans.insert(i, spans);
                    w.order.insert((generation, i));
                    ended = Some(why);
                    break;
                }
            }
            let Walk { texts, spans, .. } = &mut w;
            texts.retain(|k, _| spans.contains_key(k));
        }
        stats.bytes = w.bytes;
        let end = ended.unwrap_or("done");
        metrics::counter!("leep_line_log_page_ends_total", "end" => end).increment(1);
        let next = if ended.is_some() {
            next_cursor(&mut w, fp)
        } else {
            None
        };
        Ok((
            LineLogResponse {
                entries,
                stops: w.stops,
                next,
            },
            stats,
        ))
    }
}

/// Per line of a version a step diffs, as [`MAX_VERSION_LINES`] says.
const DIFF_PER_LINE: u64 = 70;

/// About the most a page over `g` holds, the asked version having `bpl`
/// bytes per line: the versions read ([`MAX_BYTES_READ`], and a step past
/// it of a version and its parents), never more than all of them, and one
/// step's diffs.
fn page_estimate(g: &crate::blame_follow::Graph, bpl: u64) -> u64 {
    let largest = g.nodes.iter().map(|n| n.info.size).max().unwrap_or(0);
    let total: u64 = g.nodes.iter().map(|n| n.info.size).sum();
    let step = (MAX_PARENTS as u64 + 1) * largest;
    let lines = largest
        .div_ceil(bpl)
        .min(MAX_VERSION_LINES as u64)
        .min(largest);
    total.min(MAX_BYTES_READ + step) + (MAX_PARENTS as u64 + 1) * lines * DIFF_PER_LINE
}

/// Open the versions a cursor names, refusing it unless it is one this
/// history could have made for this caller.
fn check_resume(w: &mut Walk<'_>, r: Resume) -> Result<()> {
    let bad = |why: &str| Error::Invalid(format!("bad cursor: {why}"));
    if r.open.is_empty() || r.open.len() > MAX_OPEN || r.paths.len() > MAX_OPEN {
        return Err(bad("wrong number of open versions"));
    }
    let paths = r
        .paths
        .into_iter()
        .map(RepoPath::new)
        .collect::<Result<Vec<_>>>()
        .map_err(|_| bad("not a path"))?;
    let mut nodes: HashMap<(ChangesetId, &RepoPath), usize> = HashMap::new();
    for (i, n) in w.g.nodes.iter().enumerate() {
        nodes.entry((n.cs, &n.info.path)).or_insert(i);
    }
    let mut open: Vec<(usize, Vec<(u32, u32)>)> = Vec::new();
    for o in r.open {
        let path = paths
            .get(o.path as usize)
            .ok_or_else(|| bad("no such path"))?;
        let &node = nodes
            .get(&(o.cs, path))
            .ok_or_else(|| bad("names a version outside this file's history"))?;
        if open.iter().any(|(n, _)| *n == node) {
            return Err(bad("names a version twice"));
        }
        let sorted = o.spans.windows(2).all(|p| p[0].1 < p[1].0);
        if o.spans.is_empty()
            || o.spans.len() > MAX_SPANS
            || !sorted
            || o.spans.iter().any(|&(s, e)| e <= s)
        {
            return Err(bad("bad line ranges"));
        }
        open.push((node, o.spans));
    }
    for (node, spans) in open {
        if !w.readable(node) {
            return Err(bad("names a version you may not read"));
        }
        w.spans.insert(node, spans);
        w.order.insert((w.g.nodes[node].generation, node));
    }
    Ok(())
}

/// The cursor for the versions still open. If they do not fit in one, the
/// oldest end with a `too_many_lines` stop until they do.
fn next_cursor(w: &mut Walk<'_>, fp: Fingerprint) -> Option<String> {
    loop {
        let mut paths: Vec<String> = Vec::new();
        let mut open = Vec::new();
        for &(_, i) in w.order.iter().rev() {
            let n = &w.g.nodes[i];
            let p = match paths.iter().position(|p| p == n.info.path.as_str()) {
                Some(p) => p,
                None => {
                    paths.push(n.info.path.as_str().to_string());
                    paths.len() - 1
                }
            };
            open.push(Open {
                cs: n.cs,
                path: p as u32,
                spans: w.spans[&i].clone(),
            });
        }
        if open.is_empty() {
            return None;
        }
        if let Some(text) = cursor::encode(CursorKind::LineLog, fp, &Resume { paths, open }) {
            return Some(text);
        }
        let &(generation, i) = w.order.first().expect("open versions");
        w.order.remove(&(generation, i));
        w.spans.remove(&i);
        w.stop(i, stops::TOO_MANY_LINES);
    }
}

/// Diff version `i` against its parents' versions over `spans`, first
/// parent first, each read only when the ones before it did not explain the
/// spans: its entry, if it changed them, and the spans followed into the
/// parents. `first`: the page's first version, which always completes.
/// Stops are recorded only by a step that returns `Done`.
async fn step(w: &mut Walk<'_>, i: usize, spans: &[(u32, u32)], first: bool) -> Result<Stepped> {
    if !w.readable(i) {
        return Ok(Stepped::Done(None));
    }
    if w.g.nodes[i].cut {
        w.stop(i, stops::WALK_LIMIT);
        return Ok(Stepped::Done(None));
    }
    let own = match w.text(i, first).await? {
        Text::Read(t) => t,
        Text::Stop(reason) => {
            w.stop(i, reason);
            return Ok(Stepped::Done(None));
        }
        Text::Later(why) => return Ok(Stepped::Later(why)),
    };
    let own_lines = line_count(&own);
    if spans.iter().any(|&(_, e)| e as usize > own_lines) {
        return Err(Error::Invalid(
            "bad cursor: a line range past the end of the file".into(),
        ));
    }
    let node = &w.g.nodes[i];
    let mut sides = node.sides.clone();
    sides.sort_unstable();
    let mut parents: Vec<usize> = node
        .base
        .into_iter()
        .chain(sides.into_iter().map(|(_, s)| s))
        .collect();
    let (cs, path, renamed, base) = (node.cs, node.info.path.clone(), node.renamed, node.base);
    let had_parents = !parents.is_empty();
    // The parents' stops, recorded only once the step is sure to complete
    // without a parent that explains the spans: a step put back for the
    // next page would report them twice, and an explained version lost
    // nothing.
    let mut held: Vec<(usize, &'static str)> = parents
        .split_off(parents.len().min(MAX_PARENTS))
        .into_iter()
        .map(|p| (p, stops::TOO_MANY_PARENTS))
        .collect();
    // The parents read so far: (node, text, diff, each span through it).
    let mut usable: Vec<(usize, Arc<String>, Ops, Vec<Mapped>)> = Vec::new();
    for p in parents {
        if !w.readable(p) {
            continue;
        }
        let text = match w.text(p, first).await? {
            Text::Read(t) => t,
            Text::Stop(reason) => {
                held.push((p, reason));
                continue;
            }
            Text::Later(why) => return Ok(Stepped::Later(why)),
        };
        let ops = diff_pairs(Arc::new(vec![text.clone(), own.clone()]), vec![(0, 1)])
            .await?
            .pop()
            .map(|ops| hunks(&ops))
            .unwrap_or_default();
        let mapped: Vec<Mapped> = spans
            .iter()
            .map(|&(s, e)| map_span(&ops, s as usize, e as usize))
            .collect();
        if mapped.iter().all(|m| !m.0) {
            // A parent the spans are the same in explains them all.
            let follow = follow_of(&mapped);
            if !follow.is_empty() {
                w.open(p, follow);
            }
            return Ok(Stepped::Done(None));
        }
        usable.push((p, text, ops, mapped));
    }
    // Each changed part: (new span, where it starts in the parent, the
    // parent lines it comes from).
    let mut parts: Vec<(usize, usize, u32, std::ops::Range<usize>)> = Vec::new();
    let old_text = usable.first().map(|u| u.1.clone());
    match usable.first() {
        // The file is created here, or every parent's version ended its
        // line with a stop: the spans' lines whole.
        None => {
            for &(s, e) in spans {
                parts.push((s as usize, e as usize, 0, 0..0));
            }
        }
        Some((_, _, ops, mapped)) => {
            for (&(s, e), &(changed, from)) in spans.iter().zip(mapped) {
                if !changed {
                    continue;
                }
                let (old_start, old) = match from {
                    Some((a, b)) => (a as u32 + 1, a..b),
                    None => {
                        let at = insert_point(ops, s as usize);
                        (at as u32, at..at)
                    }
                };
                parts.push((s as usize, e as usize, old_start, old));
            }
        }
    }
    // The entry's size as sent, before any of it is built.
    let old_str = old_text.as_deref().map_or("", |t| t.as_str());
    let (mut lines, mut bytes) = (0usize, 0usize);
    for (s, e, _, old) in &parts {
        lines += (e - s) + old.len();
        bytes += lines_in(&own, *s, *e).map(sent).sum::<usize>();
        bytes += lines_in(old_str, old.start, old.end)
            .map(sent)
            .sum::<usize>();
    }
    let omitted = lines > MAX_ENTRY_LINES || bytes > MAX_ENTRY_BYTES;
    let bytes = if omitted { 0 } else { bytes };
    if !first && w.answer + bytes > MAX_ANSWER_BYTES {
        return Ok(Stepped::Later("answer"));
    }
    for (p, reason) in held {
        w.stop(p, reason);
    }
    for (p, _, _, mapped) in &usable {
        let follow = follow_of(mapped);
        if !follow.is_empty() {
            w.open(*p, follow);
        }
    }
    w.answer += bytes;
    let text_of = |t: &str, r: std::ops::Range<usize>| -> Vec<String> {
        if omitted {
            Vec::new()
        } else {
            lines_in(t, r.start, r.end).map(String::from).collect()
        }
    };
    let ranges = parts
        .into_iter()
        .map(|(s, e, old_start, old)| LineRange {
            old_start,
            old_lines: old.len() as u32,
            new_start: s as u32 + 1,
            new_lines: (e - s) as u32,
            old: text_of(old_str, old),
            new: text_of(&own, s..e),
        })
        .collect();
    let from = usable
        .first()
        .filter(|u| renamed && base == Some(u.0))
        .map(|u| w.g.nodes[u.0].info.path.clone())
        .filter(|p| *p != path);
    Ok(Stepped::Done(Some(Box::new(LineLogEntry {
        changeset: w.repo.info(cs).await?,
        path,
        from,
        created: !had_parents,
        text_omitted: omitted,
        ranges,
    }))))
}

/// The parent spans a version's spans come from, through one diff.
fn follow_of(mapped: &[Mapped]) -> Vec<(u32, u32)> {
    mapped
        .iter()
        .filter_map(|(_, m)| m.map(|(a, b)| (a as u32, b as u32)))
        .collect()
}

/// The parent line after which new line `s`, which the parent lacks, was
/// inserted.
fn insert_point(ops: &Ops, s: usize) -> usize {
    ops.iter()
        .find(|(_, _, new)| new.start <= s && s < new.end)
        .map_or(0, |(_, old, _)| old.start)
}

#[cfg(test)]
#[path = "line_log_tests.rs"]
mod tests;

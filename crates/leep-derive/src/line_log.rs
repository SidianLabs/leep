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

use leep_core::api::{FileInfo, LineLogEntry, LineLogResponse, LineLogStop, LineRange};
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
/// Bytes of range text a page holds before it stops.
const MAX_ANSWER_BYTES: usize = 4 << 20;
/// Largest version diffed; a larger one ends its line with a `too_large`
/// stop.
pub const MAX_VERSION_BYTES: u64 = 16 << 20;
/// Most versions open at once (lines of history still followed). Past it a
/// line ends with a `too_many_lines` stop. Also what keeps a cursor short.
pub const MAX_OPEN: usize = 64;
/// Most separate ranges one open version follows.
pub const MAX_SPANS: usize = 16;

/// Why a line of history ended before the file's creation.
pub mod stops {
    /// A version is not UTF-8.
    pub const NOT_TEXT: &str = "not_text";
    /// A version is larger than [`super::MAX_VERSION_BYTES`].
    pub const TOO_LARGE: &str = "too_large";
    /// Blame's walk bound cut a merge or rename of this version.
    pub const WALK_LIMIT: &str = "walk_limit";
    /// More than [`super::MAX_OPEN`] versions, or [`super::MAX_SPANS`]
    /// ranges in one, were open.
    pub const TOO_MANY_LINES: &str = "too_many_lines";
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

/// Why a page ended, for the metrics.
fn end_label(entries: bool, bytes: bool, time: bool) -> &'static str {
    if entries {
        "entries"
    } else if bytes {
        "bytes"
    } else if time {
        "time"
    } else {
        "answer"
    }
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
pub(crate) fn map_span(ops: &Ops, s: usize, e: usize) -> (bool, Option<(usize, usize)>) {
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

/// A version's text as lines, or why it has none.
enum Text {
    Lines(Arc<String>),
    Stop(&'static str),
}

/// One page's walk.
struct Walk<'a> {
    repo: &'a Repo,
    g: Graph,
    principal: Option<&'a str>,
    /// Open versions by (generation, node), newest popped first.
    order: BTreeSet<(u64, usize)>,
    spans: HashMap<usize, Vec<(u32, u32)>>,
    texts: HashMap<usize, Arc<String>>,
    bytes: u64,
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

    /// The texts of `nodes`, read together, kept until their versions are
    /// done with.
    async fn texts(&mut self, nodes: &[usize]) -> Result<Vec<Text>> {
        let mut out: Vec<Option<Text>> = Vec::with_capacity(nodes.len());
        let mut want: Vec<usize> = Vec::new();
        for &i in nodes {
            let info = &self.g.nodes[i].info;
            if let Some(t) = self.texts.get(&i) {
                out.push(Some(Text::Lines(t.clone())));
            } else if info.size > MAX_VERSION_BYTES {
                out.push(Some(Text::Stop(stops::TOO_LARGE)));
            } else {
                out.push(None);
                want.push(i);
            }
        }
        if !want.is_empty() {
            let infos: Vec<&FileInfo> = want.iter().map(|&i| &self.g.nodes[i].info).collect();
            let read = self.repo.texts_of(&infos).await?;
            let size: u64 = infos.iter().map(|i| i.size).sum();
            self.bytes += size;
            metrics::counter!("leep_line_log_bytes_read_total").increment(size);
            for (&i, t) in want.iter().zip(read) {
                if let Some(t) = t {
                    self.texts.insert(i, t);
                }
            }
        }
        Ok(nodes
            .iter()
            .zip(out)
            .map(|(&i, t)| {
                t.unwrap_or_else(|| match self.texts.get(&i) {
                    Some(t) => Text::Lines(t.clone()),
                    None => Text::Stop(stops::NOT_TEXT),
                })
            })
            .collect())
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

impl Repo {
    /// One page of the history of lines `q.start..=q.end` of `q.path` at
    /// `id` (ADR 0144).
    pub async fn line_log(&self, id: ChangesetId, q: &LineLogQuery<'_>) -> Result<LineLogResponse> {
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
        let lines = split_lines(&top_text).count();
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
        let g = self
            .blame_graph(id, tip, q.path, Some(cuts), false, FOLLOW_WALKS)
            .await?;
        let top = g.top;
        let mut w = Walk {
            repo: self,
            g,
            principal: q.principal,
            order: BTreeSet::new(),
            spans: HashMap::new(),
            texts: HashMap::new(),
            bytes: 0,
            stops: Vec::new(),
        };
        w.texts.insert(top, top_text);
        match resume {
            None => w.open(top, vec![(q.start - 1, q.end)]),
            Some(r) => check_resume(&mut w, r)?,
        }
        metrics::counter!("leep_line_log_pages_total").increment(1);
        let mut entries: Vec<LineLogEntry> = Vec::new();
        let (mut answer, mut done) = (0usize, 0usize);
        while let Some(&(generation, i)) = w.order.last() {
            if done > 0 {
                let full = entries.len() >= limit;
                let bytes = w.bytes >= MAX_BYTES_READ;
                let time = started.elapsed() >= MAX_TIME;
                if full || bytes || time || answer >= MAX_ANSWER_BYTES {
                    metrics::counter!("leep_line_log_page_ends_total", "end" => end_label(full, bytes, time))
                        .increment(1);
                    let next = next_cursor(&mut w, fp);
                    return Ok(LineLogResponse {
                        entries,
                        stops: w.stops,
                        next,
                        ..Default::default()
                    });
                }
            }
            w.order.remove(&(generation, i));
            let spans = w.spans.remove(&i).unwrap_or_default();
            done += 1;
            metrics::counter!("leep_line_log_versions_total").increment(1);
            if let Some(entry) = step(&mut w, i, spans).await? {
                answer += entry
                    .ranges
                    .iter()
                    .flat_map(|r| r.old.iter().chain(&r.new))
                    .map(String::len)
                    .sum::<usize>();
                entries.push(entry);
            }
            let Walk { texts, spans, .. } = &mut w;
            texts.retain(|k, _| spans.contains_key(k));
        }
        metrics::counter!("leep_line_log_page_ends_total", "end" => "done").increment(1);
        Ok(LineLogResponse {
            entries,
            stops: w.stops,
            ..Default::default()
        })
    }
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

/// Diff version `i` against its parents' versions over `spans`: its entry,
/// if it changed them, and the spans followed into the parents.
async fn step(w: &mut Walk<'_>, i: usize, spans: Vec<(u32, u32)>) -> Result<Option<LineLogEntry>> {
    if !w.readable(i) {
        return Ok(None);
    }
    if w.g.nodes[i].cut {
        w.stop(i, stops::WALK_LIMIT);
        return Ok(None);
    }
    let node = &w.g.nodes[i];
    let mut sides = node.sides.clone();
    sides.sort_unstable();
    let parents: Vec<usize> = node
        .base
        .into_iter()
        .chain(sides.into_iter().map(|(_, s)| s))
        .collect();
    let (cs, path, renamed, base) = (node.cs, node.info.path.clone(), node.renamed, node.base);
    let mut want = vec![i];
    want.extend(&parents);
    let texts = w.texts(&want).await?;
    let own = match &texts[0] {
        Text::Lines(t) => t.clone(),
        Text::Stop(reason) => {
            w.stop(i, reason);
            return Ok(None);
        }
    };
    let own_lines: Vec<&str> = split_lines(&own).collect();
    if spans.iter().any(|&(_, e)| e as usize > own_lines.len()) {
        return Err(Error::Invalid(
            "bad cursor: a line range past the end of the file".into(),
        ));
    }
    let lines_of = |r: std::ops::Range<usize>, of: &[&str]| -> Vec<String> {
        of[r].iter().map(|l| l.to_string()).collect()
    };
    // The parents that can be followed: readable text.
    let mut arena: Vec<Arc<String>> = vec![own.clone()];
    let mut usable: Vec<(usize, usize)> = Vec::new();
    for (k, &p) in parents.iter().enumerate() {
        if !w.readable(p) {
            continue;
        }
        match &texts[k + 1] {
            Text::Lines(t) => {
                arena.push(t.clone());
                usable.push((p, arena.len() - 1));
            }
            Text::Stop(reason) => w.stop(p, reason),
        }
    }
    // No parent version to diff against: the file is created here, or
    // every parent's version ended its line with a stop.
    if usable.is_empty() {
        let ranges = spans
            .iter()
            .map(|&(s, e)| LineRange {
                old_start: 0,
                new_start: s + 1,
                old: Vec::new(),
                new: lines_of(s as usize..e as usize, &own_lines),
            })
            .collect();
        return Ok(Some(LineLogEntry {
            changeset: w.repo.info(cs).await?,
            path,
            from: None,
            created: parents.is_empty(),
            ranges,
        }));
    }
    let pairs = usable.iter().map(|&(_, t)| (t, 0)).collect();
    let diffs: Vec<Ops> = diff_pairs(Arc::new(arena.clone()), pairs)
        .await?
        .iter()
        .map(hunks)
        .collect();
    // Per usable parent: whether the spans changed, which did, and where
    // they come from there.
    let mut mapped: Vec<(bool, Vec<(bool, Option<(usize, usize)>)>)> = Vec::new();
    for ops in &diffs {
        let mut any = false;
        let mut per = Vec::new();
        for &(s, e) in &spans {
            let (changed, from) = map_span(ops, s as usize, e as usize);
            any |= changed;
            per.push((changed, from));
        }
        mapped.push((any, per));
    }
    let follow = |k: usize| -> Vec<(u32, u32)> {
        mapped[k]
            .1
            .iter()
            .filter_map(|(_, m)| m.map(|(a, b)| (a as u32, b as u32)))
            .collect()
    };
    // A parent the spans are the same in explains them all.
    if let Some(k) = mapped.iter().position(|(any, _)| !any) {
        let spans = follow(k);
        if !spans.is_empty() {
            w.open(usable[k].0, spans);
        }
        return Ok(None);
    }
    for k in 0..usable.len() {
        let spans = follow(k);
        if !spans.is_empty() {
            w.open(usable[k].0, spans);
        }
    }
    // The entry is against the first parent with text.
    let (p0, t0) = usable[0];
    let old_text = arena[t0].clone();
    let old_lines: Vec<&str> = split_lines(&old_text).collect();
    let mut ranges = Vec::new();
    for (&(s, e), &(changed, from)) in spans.iter().zip(&mapped[0].1) {
        if !changed {
            continue;
        }
        let (old_start, old) = match from {
            Some((a, b)) => (a as u32 + 1, lines_of(a..b, &old_lines)),
            None => (insert_point(&diffs[0], s as usize) as u32, Vec::new()),
        };
        ranges.push(LineRange {
            old_start,
            new_start: s + 1,
            old,
            new: lines_of(s as usize..e as usize, &own_lines),
        });
    }
    let from = (renamed && base == Some(p0))
        .then(|| w.g.nodes[p0].info.path.clone())
        .filter(|p| *p != path);
    Ok(Some(LineLogEntry {
        changeset: w.repo.info(cs).await?,
        path,
        from,
        created: false,
        ranges,
    }))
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

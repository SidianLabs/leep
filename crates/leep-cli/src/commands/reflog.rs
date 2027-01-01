//! `leep reflog` and `leep undo`: see how refs moved and move one back.
//!
//! Undo is a client-side compare-and-swap against the server's ref log
//! (ADR 0018): it reads the entry, then swaps the ref from its current value
//! to the entry's old one. The swap goes through the ordinary ref endpoint, so
//! every server policy applies, and a concurrent move fails with 409 instead
//! of being overwritten. The working copy is never touched.

use std::path::Path;

use clap::Args;
use leep_core::api::{error_code, CasRefRequest};
use leep_core::outln;
use leep_core::refname::NOT_FORWARD_MARKER;
use leep_core::{ChangesetId, RefLogEntry};

use serde::{Deserialize, Serialize};

use super::{print_json, Remote};
use crate::client::moved_on;
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{one_line, plural, short, utc_time};

/// Most entries one server request returns.
const PAGE: usize = 1000;

#[derive(Args, Debug)]
pub struct ReflogArgs {
    /// Show only this ref (default: every ref).
    pub refname: Option<String>,
    /// How many entries to show, newest first.
    #[arg(short = 'n', long = "limit", default_value_t = 20)]
    pub limit: usize,
}

#[derive(Args, Debug)]
pub struct UndoArgs {
    /// Ref to move back (default: the working copy's target ref).
    pub refname: Option<String>,
    /// Restore the value the ref had before this log entry (see `leep
    /// reflog`), instead of before its latest move. Every move after it is
    /// taken back too.
    #[arg(long = "to", value_name = "SEQ")]
    pub to: Option<u64>,
    /// Take back moves made by someone else too.
    #[arg(long)]
    pub force: bool,
}

/// Most log entries `undo --to` reads to see whose moves it takes back.
const MAX_TAKEN_BACK: usize = 10 * PAGE;
/// Most entries read below a refused move to find the caller's own land.
const OWN_LAND_LOOK: usize = 100;
/// Longest straight line of changesets counted as leaving a ref.
const MAX_COUNTED: u32 = 200;

/// `.leep/undo.json`: the undos this working copy sent whose outcome it has
/// not printed yet, one per ref. A run of `leep undo` cut off after its
/// write went out leaves its record, and the next undo of that ref tells a
/// run again (the undo is done; nothing to do) from an undo of the undo,
/// which redoes. A file of its own, not `state.json`: undo holds no working
/// copy lock, and a lost record costs only today's answer.
pub const UNDO_FILE: &str = "undo.json";
/// Most records kept, one per ref; the oldest go first.
const MAX_SENT: usize = 32;
/// Largest record file read; a bigger one is not leep's and is ignored.
const SENT_LIMIT: u64 = 64 * 1024;

/// An undo sent: what it takes back, where the ref was, and who sent it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Sent {
    name: String,
    /// The entry it takes back.
    undone: u64,
    /// The ref's newest log entry when it was sent: the undo's own entry
    /// comes straight after it.
    newest: u64,
    from: Option<ChangesetId>,
    to: Option<ChangesetId>,
    /// The caller's principal; `None` where the server names no one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor: Option<String>,
}

fn read_sent(dir: &Path) -> Vec<Sent> {
    crate::records::read_plain(&dir.join(UNDO_FILE), Some(SENT_LIMIT))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Best effort: a record not written or not removed costs only the
/// answer undo gave before it kept one.
fn write_sent(dir: &Path, all: &[Sent]) {
    let path = dir.join(UNDO_FILE);
    if all.is_empty() {
        let _ = std::fs::remove_file(&path);
    } else if let Ok(b) = serde_json::to_vec(all) {
        let _ = crate::state::atomic_write(&path, &b);
    }
}

fn put_sent(dir: &Path, sent: &Sent) {
    let mut all = read_sent(dir);
    all.retain(|s| s.name != sent.name);
    all.push(sent.clone());
    let over = all.len().saturating_sub(MAX_SENT);
    all.drain(..over);
    write_sent(dir, &all);
}

fn forget_sent(dir: Option<&Path>, name: &str) {
    let Some(dir) = dir else { return };
    let mut all = read_sent(dir);
    let n = all.len();
    all.retain(|s| s.name != name);
    if all.len() != n {
        write_sent(dir, &all);
    }
}

/// Whether `e`, the ref's newest log entry with `below` the one under it,
/// is the write of the undo `s`: nothing else moved the ref in between.
fn is_sent(s: &Sent, e: &RefLogEntry, below: Option<u64>) -> bool {
    e.operation == "undo"
        && e.message.as_deref() == Some(format!("undo of {}", s.undone).as_str())
        && e.name == s.name
        && (e.old, e.new) == (s.from, s.to)
        && below == Some(s.newest)
}

/// Whose undo entry `e`, found where `s` would have written, is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Whose {
    /// Recorded under the principal that sent `s`.
    Ours,
    /// The sender's principal is not known (a server without tokens, or
    /// one that does not answer `whoami`), so another client's undo of the
    /// same entry would look the same.
    CannotTell,
    /// Someone else's: the sender was known and the entry names another
    /// principal, or none.
    Theirs,
}

fn whose(s: &Sent, e: &RefLogEntry) -> Whose {
    match (&s.actor, &e.actor) {
        (Some(a), Some(b)) if a == b => Whose::Ours,
        (Some(_), _) => Whose::Theirs,
        (None, _) => Whose::CannotTell,
    }
}

/// The words for an undo entry that could be another client's.
const CANNOT_TELL: &str = "the server did not say who this client is, so another client's \
                           undo of the same entry would look the same";

/// A run again of an undo of `name` whose record `s` this working copy
/// kept: when the ref's newest entry `m` is that undo, with nothing since,
/// the answer that it is done (exit 6). `None` to go on as any undo; the
/// record is dropped either way, and kept only when a read fails.
fn run_again(
    r: &Remote,
    dir: &Path,
    s: &Sent,
    taken: &[RefLogEntry],
    current: Option<ChangesetId>,
) -> Result<Option<CliError>> {
    let m = &taken[0];
    let below = match taken.get(1) {
        Some(e) => Some(e.seq),
        None if m.operation == "undo" => r
            .client
            .ref_log(Some(&s.name), Some(m.seq), 1)?
            .entries
            .first()
            .map(|e| e.seq),
        None => None,
    };
    forget_sent(Some(dir), &s.name);
    if current != m.new || !is_sent(s, m, below) {
        return Ok(None);
    }
    let who = whose(s, m);
    if who == Whose::Theirs {
        return Ok(None);
    }
    let name = &s.name;
    let mut hint = "the undo this working copy sent for it was cut off before it said what it \
                    did"
    .to_string();
    if who == Whose::CannotTell {
        hint.push_str(&format!(
            ", and entry {} is most likely it, but {CANNOT_TELL}; either way {name} is where \
             the undo asked",
            m.seq
        ));
    }
    hint.push_str(&format!(
        ". To take back that undo (a redo): `leep undo {name} --to {}`",
        m.seq
    ));
    Ok(Some(
        CliError::nothing_to_do(format!(
            "entry {} of {name} is already taken back (entry {}); nothing was done",
            s.undone, m.seq
        ))
        .with_hint(hint),
    ))
}

/// After the answer to undo `s` was lost: the entry it wrote, when the
/// ref's log shows it (with whose it is), read once.
fn look_after_loss(r: &Remote, s: &Sent) -> Option<(RefLogEntry, Whose)> {
    let log = r
        .client
        .for_an_extra()
        .ref_log(Some(&s.name), None, 2)
        .ok()?;
    let e = log.entries.first()?;
    is_sent(s, e, log.entries.get(1).map(|b| b.seq)).then(|| (e.clone(), whose(s, e)))
}

fn side(id: Option<ChangesetId>) -> String {
    id.map_or_else(|| "-".to_string(), short)
}

/// `seq  time  actor  operation  ref  old -> new  [land=ID]  message`; `-`
/// stands for a missing actor or id (a create has no old value, a delete no
/// new one). `land=` names the land id of a land that carried one.
fn entry_line(e: &RefLogEntry) -> String {
    let mut line = format!(
        "{}  {}  {}  {}  {}  {} -> {}",
        e.seq,
        utc_time(e.time),
        one_line(e.actor.as_deref().unwrap_or("-")),
        one_line(&e.operation),
        one_line(&e.name),
        side(e.old),
        side(e.new),
    );
    if let Some(id) = &e.land_id {
        line.push_str(&format!("  land={id}"));
    }
    if let Some(m) = &e.message {
        line.push_str("  ");
        line.push_str(&crate::fmt::prose_line(m));
    }
    line
}

pub fn reflog(r: &Remote, args: &ReflogArgs) -> Result<i32> {
    let mut entries = Vec::new();
    let mut before = None;
    let mut after: Option<String> = None;
    while entries.len() < args.limit {
        let want = (args.limit - entries.len()).min(PAGE);
        let page =
            r.client
                .ref_log_page(args.refname.as_deref(), before, after.as_deref(), want)?;
        let last = page.entries.last().map(|e| e.seq);
        let full = page.entries.len() == want;
        entries.extend(page.entries);
        // Follow the server's cursor; a server without cursors pages by
        // `seq`, and a full page from it may have more behind it.
        match (page.next, last) {
            (Some(next), _) => {
                moved_on(after.as_deref(), Some(&next))?;
                (before, after) = (None, Some(next));
            }
            (None, Some(last)) if full && after.is_none() => {
                seq_moved_on(before, last)?;
                before = Some(last);
            }
            _ => break,
        }
    }
    if r.json {
        print_json(&serde_json::json!({ "entries": entries }))?;
    } else {
        for e in &entries {
            outln!("{}", entry_line(e));
        }
    }
    Ok(0)
}

/// Who the caller is, as far as the server says.
enum Caller {
    /// The token's principal: what the server records as each move's actor.
    Named(String),
    /// The server has no tokens, so it names no one.
    NoTokens,
    /// The server is too old to answer `/v1/whoami` (404).
    NotSaid,
}

impl Caller {
    fn name(&self) -> Option<&str> {
        match self {
            Caller::Named(n) => Some(n),
            _ => None,
        }
    }

    /// The line that says undo cannot tell whose moves these are.
    fn cannot_tell(&self) -> Option<&'static str> {
        match self {
            Caller::Named(_) => None,
            Caller::NoTokens => Some("This server has no tokens"),
            Caller::NotSaid => Some("This server does not say who you are (no /v1/whoami)"),
        }
    }
}

/// Whether an entry counts as someone else's move, against the caller's
/// principal `me` (`None` when the server names no one). With a principal,
/// a move with no actor counts as someone else's: made before actors were
/// recorded, or by an import or an operator command, it cannot be shown to
/// be the caller's.
fn foreign(e: &RefLogEntry, me: Option<&str>) -> bool {
    match me {
        Some(me) => e.actor.as_deref() != Some(me),
        // Nothing can be the caller's: a move with no actor goes through,
        // as no move can be told apart, and one with an actor (recorded
        // when the server named principals) counts as someone else's.
        None => e.actor.is_some(),
    }
}

/// `alice, land at TIME (entry 15, 87503b38af64 -> 82b071c160ea)`, or
/// `no recorded principal, ...` for a move with no actor.
fn move_said(e: &RefLogEntry) -> String {
    let who = e
        .actor
        .as_deref()
        .map_or_else(|| "no recorded principal".to_string(), one_line);
    format!(
        "{who}, {} at {} (entry {}, {} -> {})",
        one_line(&e.operation),
        utc_time(e.time),
        e.seq,
        side(e.old),
        side(e.new)
    )
}

/// The entries of `name` from the newest down to `seq`, which must be among
/// them: what `undo --to seq` takes back. `None` past [`MAX_TAKEN_BACK`].
fn entries_down_to(r: &Remote, name: &str, seq: u64) -> Result<Option<Vec<RefLogEntry>>> {
    let mut out: Vec<RefLogEntry> = Vec::new();
    let (mut before, mut after): (Option<u64>, Option<String>) = (None, None);
    loop {
        let page = r
            .client
            .ref_log_page(Some(name), before, after.as_deref(), PAGE)?;
        let full = page.entries.len() == PAGE;
        let last = page.entries.last().map(|e| e.seq);
        for e in page.entries {
            if e.seq < seq {
                return Err(not_logged(name, seq));
            }
            let found = e.seq == seq;
            out.push(e);
            if found {
                return Ok(Some(out));
            }
            if out.len() >= MAX_TAKEN_BACK {
                return Ok(None);
            }
        }
        match (page.next, last) {
            (Some(next), _) => {
                moved_on(after.as_deref(), Some(&next))?;
                (before, after) = (None, Some(next));
            }
            (None, Some(last)) if full && after.is_none() => {
                seq_moved_on(before, last)?;
                before = Some(last);
            }
            _ => return Err(not_logged(name, seq)),
        }
    }
}

/// A server without cursors pages by `seq`: the next full page must end
/// below the one before, else it would be asked for ever.
fn seq_moved_on(before: Option<u64>, last: u64) -> Result<()> {
    if before.is_some_and(|b| last >= b) {
        return Err(CliError::server(format!(
            "the server answered a page ending at seq {last} when asked for those before {}; \
             stopped rather than ask again",
            before.unwrap_or(last)
        )));
    }
    Ok(())
}

fn too_many(name: &str, seq: u64) -> CliError {
    CliError::user(format!(
        "{name} moved more than {MAX_TAKEN_BACK} times after entry {seq}; undo does not read \
         that far to see whose moves they are, and changed nothing"
    ))
    .with_hint(format!(
        "`leep reflog {name} -n 50` shows the newest; `leep undo {name} --to {seq} --force` \
         moves it back without looking"
    ))
}

/// Entry `seq` of `name` alone.
fn entry_at(r: &Remote, name: &str, seq: u64) -> Result<RefLogEntry> {
    r.client
        .ref_log(Some(name), Some(seq.saturating_add(1)), 1)?
        .entries
        .into_iter()
        .next()
        .filter(|e| e.seq == seq)
        .ok_or_else(|| not_logged(name, seq))
}

fn moved_while_undoing(
    name: &str,
    current: Option<ChangesetId>,
    logged: Option<ChangesetId>,
) -> CliError {
    CliError::lost_race(format!(
        "{name} moved while undoing it (now {}, log says {}); run `leep reflog {name}` and retry",
        side(current),
        side(logged)
    ))
}

fn not_logged(name: &str, seq: u64) -> CliError {
    CliError::not_found(format!("{name} has no log entry {seq}"))
}

/// The newest land of `me` on `name` below entry `below`, among the next
/// [`OWN_LAND_LOOK`] entries, when what it put on the ref is still in
/// `current`'s history: the change the caller likely meant to undo. With
/// whether it may have brought more than one changeset. `None` too when a
/// lookup fails.
fn own_land_below(
    r: &Remote,
    name: &str,
    below: u64,
    me: &str,
    current: Option<ChangesetId>,
) -> Option<(RefLogEntry, bool)> {
    let page = r
        .client
        .ref_log(Some(name), Some(below), OWN_LAND_LOOK)
        .ok()?;
    let e = page
        .entries
        .into_iter()
        .find(|e| e.actor.as_deref() == Some(me) && e.operation == "land")?;
    // What landed: after a rebase, `land_changeset` (what was asked for)
    // is not on the ref, and `new` is.
    let new = e.new?;
    let on = r.client.merge_base(&new, &current?).ok()?.base == Some(new);
    if !on {
        return None;
    }
    let many = e.old.is_none_or(|old| leaving(r, new, old) != Some(1));
    Some((e, many))
}

/// The refusal when `theirs` (newest first) are moves of someone else.
fn refused(
    r: &Remote,
    name: &str,
    args: &UndoArgs,
    caller: &Caller,
    theirs: &[&RefLogEntry],
    oldest: u64,
    current: Option<ChangesetId>,
) -> CliError {
    let me = caller.name();
    let mine = match caller {
        Caller::Named(m) => format!("({})", one_line(m)),
        Caller::NoTokens => "(you have no principal on this server)".to_string(),
        Caller::NotSaid => "(this server does not say who you are)".to_string(),
    };
    let mut msg = match (args.to, theirs) {
        (None, [e]) => format!(
            "the last move of {name} is not yours {mine}: {}; undo changed nothing",
            move_said(e)
        ),
        _ => {
            let mut m = format!(
                "undo --to {oldest} takes back every move of {name} since, and {} of them {} \
                 not yours {mine}; undo changed nothing:",
                theirs.len(),
                if theirs.len() == 1 { "is" } else { "are" },
            );
            for e in theirs.iter().take(10) {
                m.push_str(&format!("\n  {}", move_said(e)));
            }
            if theirs.len() > 10 {
                m.push_str(&format!("\n  and {} more", theirs.len() - 10));
            }
            m
        }
    };
    let client = r.client.for_an_extra();
    let extra = Remote {
        client: &client,
        ..*r
    };
    let own = me.and_then(|m| own_land_below(&extra, name, oldest, m, current));
    let revert = match &own {
        Some((e, many)) => format!(
            "to take back your own land (entry {}), `leep revert {}`{} and `leep land`",
            e.seq,
            side_full(e.new),
            if *many {
                " (once per changeset the move brought in)"
            } else {
                ""
            }
        ),
        None => "to take back one change, `leep revert ID` and `leep land`".to_string(),
    };
    if let Some(line) = caller.cannot_tell() {
        msg.push_str(&format!(
            "\n{line}, so undo cannot tell whose moves these are."
        ));
    }
    let again = match args.to {
        Some(seq) => format!("leep undo {name} --to {seq} --force"),
        None => format!("leep undo {name} --force"),
    };
    CliError::user(msg).with_hint(format!(
        "{revert}; to move {name} back all the same, `{again}`"
    ))
}

/// Which way the ref went: `back` to an ancestor, `forward` to a
/// descendant, `sideways` to neither, or `deleted` / `recreated`; `None`
/// when the server could not say.
fn direction(
    r: &Remote,
    from: Option<ChangesetId>,
    to: Option<ChangesetId>,
) -> Option<&'static str> {
    Some(match (from, to) {
        (Some(_), None) => "deleted",
        (None, _) => "recreated",
        (Some(f), Some(t)) => match r.client.merge_base(&f, &t).ok()?.base {
            Some(b) if b == t => "back",
            Some(b) if b == f => "forward",
            _ => "sideways",
        },
    })
}

fn side_full(id: Option<ChangesetId>) -> String {
    id.map_or_else(|| "ID".into(), |id| id.to_string())
}

/// How many changesets leave the ref going back from `from` to its
/// ancestor `to`, when the way is a straight line within one page of the
/// log; `None` otherwise.
fn leaving(r: &Remote, from: ChangesetId, to: ChangesetId) -> Option<u32> {
    let q = crate::client::LogQuery {
        limit: Some(MAX_COUNTED + 1),
        ..Default::default()
    };
    let page = r.client.log_summary(&from, &q).ok()?;
    let mut at = from;
    for (n, e) in page.entries.iter().enumerate() {
        if e.id != at || e.parents.len() != 1 {
            return None;
        }
        at = e.parents[0];
        if at == to {
            return Some(n as u32 + 1);
        }
    }
    None
}

/// `leep undo` outside a working copy: nowhere to keep a record of the undo
/// sent, so only a lost answer in the same run is looked into.
pub fn undo(r: &Remote, args: &UndoArgs) -> Result<i32> {
    undo_in(r, args, None)
}

/// `leep undo`; `dir`, the working copy's `.leep`, keeps the record
/// ([`UNDO_FILE`]) that tells a run again from an undo of the undo.
pub fn undo_in(r: &Remote, args: &UndoArgs, dir: Option<&Path>) -> Result<i32> {
    let name = args.refname.as_deref().unwrap_or(r.target_ref);
    // `taken`: newest first, down to the entry undone. `unread` says why
    // they are not all of what the undo takes back (only with --force).
    let (taken, mut unread): (Vec<RefLogEntry>, Option<String>) = match args.to {
        Some(seq) => match entries_down_to(r, name, seq)? {
            Some(all) => (all, None),
            None if args.force => (
                vec![entry_at(r, name, seq)?],
                Some(format!("there are more than {MAX_TAKEN_BACK}")),
            ),
            None => return Err(too_many(name, seq)),
        },
        None => (
            vec![r
                .client
                .ref_log(Some(name), None, 1)?
                .entries
                .into_iter()
                .next()
                .ok_or_else(|| {
                    CliError::user(format!(
                        "{name} has no log entries; it has not moved since the server began \
                         recording (see `leep reflog`)"
                    ))
                })?],
            None,
        ),
    };
    let entry = taken.last().expect("at least the entry itself").clone();
    let current = r.client.get_ref(name)?.target;
    // The log's newest entry read should describe where the ref is now;
    // else a move made since would be taken back unseen.
    if unread.is_none() && current != taken[0].new {
        if args.to.is_none() || !args.force {
            return Err(moved_while_undoing(name, current, taken[0].new));
        }
        unread = Some(format!("{name} moved while undo read them"));
    }
    // Only where every entry down to the one undone was read is the
    // newest one known.
    let dir = dir.filter(|_| unread.is_none());
    if let Some(d) = dir {
        let sent = read_sent(d).into_iter().find(|s| s.name == name);
        if let Some(s) = sent.filter(|s| args.to.is_none_or(|seq| seq == s.undone)) {
            if let Some(done) = run_again(r, d, &s, &taken, current)? {
                return Err(done);
            }
        }
    }
    if current == entry.old {
        return Err(CliError::user(format!(
            "nothing to undo: {name} is already at {}",
            side(entry.old)
        )));
    }
    let caller = match r.client.whoami() {
        Ok(w) => w.name.map_or(Caller::NoTokens, Caller::Named),
        Err(e) if e.http_status() == Some(404) => Caller::NotSaid,
        Err(e) => return Err(e),
    };
    let me = caller.name();
    let theirs: Vec<&RefLogEntry> = taken.iter().filter(|e| foreign(e, me)).collect();
    if !theirs.is_empty() && !args.force {
        return Err(refused(r, name, args, &caller, &theirs, entry.seq, current));
    }
    let sent = Sent {
        name: name.to_string(),
        undone: entry.seq,
        newest: taken[0].seq,
        from: current,
        to: entry.old,
        actor: me.map(String::from),
    };
    if let Some(d) = dir {
        put_sent(d, &sent);
    }
    let answer = r.client.cas_ref(
        name,
        &CasRefRequest {
            expected: current,
            new: entry.old,
            operation: Some("undo".into()),
            message: Some(format!("undo of {}", entry.seq)),
        },
    );
    // The entry this undo wrote, when its answer was lost and the log
    // shows it.
    let mut found: Option<u64> = None;
    let resp = match answer {
        Ok(resp) => Ok(resp),
        Err(e) => {
            match e.unsure() {
                None => Err(e),
                Some(why) => match look_after_loss(r, &sent) {
                    Some((m, Whose::Theirs)) => {
                        forget_sent(dir, name);
                        return Err(CliError::nothing_to_do(format!(
                        "entry {} of {name} is taken back, by {}'s undo (entry {}), not by this \
                         one; nothing more was done",
                        entry.seq,
                        m.actor.as_deref().map_or_else(|| "someone".into(), one_line),
                        m.seq
                    ))
                        .with_hint(format!(
                        "the answer to this undo was lost; `leep reflog {name}` shows the moves"
                    )));
                    }
                    Some((m, who)) => {
                        eprintln!(
                        "note: the answer to this undo was lost; {name}'s log shows it done, as \
                         entry {}{}",
                        m.seq,
                        if who == Whose::CannotTell {
                            format!(" (most likely this undo, but {CANNOT_TELL})")
                        } else {
                            String::new()
                        }
                    );
                        found = Some(m.seq);
                        Ok(leep_core::api::CasRefResponse {
                            ok: true,
                            current: entry.old,
                        })
                    }
                    None => {
                        let next = match dir {
                            Some(_) => format!(
                                "`leep undo {name}` run again here says whether it was done, and \
                             does it if it was not"
                            ),
                            None => format!(
                                "`leep reflog {name}` shows whether its newest entry is \"undo of \
                             {}\"; run the undo again only if it is not",
                                entry.seq
                            ),
                        };
                        return Err(super::branch::unsure(
                            e,
                            why,
                            &format!("the undo of entry {} of {name}", entry.seq),
                            &next,
                        ));
                    }
                },
            }
        }
    }
    .map_err(|e| {
        forget_sent(dir, name);
        // A protected ref never moves back, so the change has to be undone
        // by a new change that goes through review and signing.
        if e.kind() != ErrorKind::User || !e.is_server(error_code::NOT_FORWARD, NOT_FORWARD_MARKER)
        {
            return e;
        }
        let undone = entry.new.map_or_else(|| "<id>".into(), |id| id.to_string());
        e.map_message(|m| {
            format!(
                "{m}\n{name} is protected, so undo cannot move it back. Revert the change \
                 instead: `leep revert {undone}` (once per changeset the move brought in), \
                 then `leep land`, which goes through review and signing."
            )
        })
    })?;
    if !resp.ok {
        forget_sent(dir, name);
        return Err(CliError::lost_race(format!(
            "{name} changed while undoing it (409 conflict, now {}); run `leep reflog {name}` \
             and retry",
            side(resp.current)
        )));
    }
    // The ref has moved: the rest only says what happened. What was taken
    // back needs no read, so it is said first: a run cut off in the reads
    // after it has still said what it did.
    let n = taken.len();
    let what = match &taken[..] {
        _ if unread.is_some() => format!(
            "Took back entry {} and every move of {name} after it; undo did not read them \
             all ({}), so whose they were is not known",
            entry.seq,
            unread.as_deref().unwrap_or_default()
        ),
        [e] => format!(
            "Took back entry {}: {} by {}",
            e.seq,
            one_line(&e.operation),
            e.actor
                .as_deref()
                .map_or_else(|| "no recorded principal".into(), one_line)
        ),
        _ => format!(
            "Took back {n} moves, entries {} to {}{}",
            entry.seq,
            taken[0].seq,
            if theirs.is_empty() {
                String::new()
            } else {
                format!(", {} of them by someone else", theirs.len())
            }
        ),
    };
    if !r.json {
        outln!("{what}.");
    }
    let client = r.client.for_an_extra();
    let r = &Remote {
        client: &client,
        ..*r
    };
    // The entry the undo wrote; a failed read only drops the exact redo hint.
    let undo_seq = found.or_else(|| {
        r.client
            .ref_log(Some(name), None, 1)
            .ok()
            .and_then(|l| l.entries.into_iter().next())
            .filter(|e| e.operation == "undo" && e.old == current && e.new == entry.old)
            .map(|e| e.seq)
    });
    let way = direction(r, current, entry.old);
    let left = match (way, current, entry.old) {
        (Some("back"), Some(f), Some(t)) => leaving(r, f, t),
        _ => None,
    };
    // Forced when it took back someone else's move, or may have.
    let forced = args.force && (!theirs.is_empty() || unread.is_some());
    if r.json {
        // Null when not all of them were read.
        let moves = unread.is_none().then(|| {
            taken
                .iter()
                .map(|e| {
                    serde_json::json!({
                        "seq": e.seq, "actor": e.actor, "operation": e.operation,
                        "old": e.old, "new": e.new, "yours": !foreign(e, me),
                    })
                })
                .collect::<Vec<_>>()
        });
        print_json(&serde_json::json!({
            "name": name, "from": current, "to": entry.old,
            "undone": entry.seq, "seq": undo_seq,
            "direction": way, "taken_back": moves, "leaving": left,
            "forced": forced,
        }))?;
        forget_sent(dir, name);
        return Ok(0);
    }
    let leave = match left {
        Some(k) => format!(
            "; {} {} {name}",
            plural(k as usize, "changeset"),
            if k == 1 { "leaves" } else { "leave" }
        ),
        None => String::new(),
    };
    match (current, entry.old) {
        (Some(from), Some(to)) => outln!(
            "Moved {name}{}: {} -> {}{leave}",
            way.map(|w| format!(" {w}")).unwrap_or_default(),
            short(from),
            short(to)
        ),
        (Some(from), None) => outln!("Deleted {name} (was {})", short(from)),
        (None, Some(to)) => outln!("Recreated {name} at {}", short(to)),
        (None, None) => unreachable!("current == old returned above"),
    }
    if let Some(line) = caller.cannot_tell() {
        outln!("{line}, so undo cannot tell whose moves these were.");
    }
    match undo_seq {
        Some(seq) => outln!("To redo: leep undo {name} --to {seq}"),
        None => outln!("To redo: leep undo {name}"),
    }
    if name == r.target_ref && entry.old.is_some() {
        outln!("The working copy is unchanged; run `leep sync` to follow {name}.");
    }
    forget_sent(dir, name);
    Ok(0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_seq_page_must_end_below_the_one_before() {
        assert!(seq_moved_on(None, 500).is_ok());
        assert!(seq_moved_on(Some(500), 400).is_ok());
        assert!(seq_moved_on(Some(500), 500).is_err());
        assert!(seq_moved_on(Some(500), 600).is_err());
    }

    use leep_core::Hash;

    use super::*;

    fn id(n: &[u8]) -> ChangesetId {
        ChangesetId(Hash::of_blob(n))
    }

    #[test]
    fn lines_show_missing_sides_and_messages() {
        let mut e = RefLogEntry {
            seq: 7,
            name: "main".into(),
            old: None,
            new: Some(id(b"a")),
            time: 0,
            actor: None,
            operation: "land".into(),
            message: None,
            land_id: None,
            land_changeset: None,
        };
        let a = short(id(b"a"));
        assert_eq!(
            entry_line(&e),
            format!("7  1970-01-01 00:00:00  -  land  main  - -> {a}")
        );
        let land = "00112233445566778899aabbccddeeff";
        e.land_id = Some(land.parse().unwrap());
        e.land_changeset = e.new;
        assert_eq!(
            entry_line(&e),
            format!("7  1970-01-01 00:00:00  -  land  main  - -> {a}  land={land}")
        );
        e.land_id = None;
        e.land_changeset = None;
        e.old = e.new;
        e.new = None;
        e.actor = Some("ci".into());
        e.message = Some("undo of 3".into());
        assert_eq!(
            entry_line(&e),
            format!("7  1970-01-01 00:00:00  ci  land  main  {a} -> -  undo of 3")
        );
    }
}

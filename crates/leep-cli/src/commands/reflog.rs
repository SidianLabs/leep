//! `leep reflog` and `leep undo`: see how refs moved and move one back.
//!
//! Undo is a client-side compare-and-swap against the server's ref log
//! (ADR 0018): it reads the entry, then swaps the ref from its current value
//! to the entry's old one. The swap goes through the ordinary ref endpoint, so
//! every server policy applies, and a concurrent move fails with 409 instead
//! of being overwritten. The working copy is never touched.

use clap::Args;
use leep_core::api::{error_code, CasRefRequest};
use leep_core::outln;
use leep_core::refname::NOT_FORWARD_MARKER;
use leep_core::{ChangesetId, RefLogEntry};

use super::{print_json, Remote};
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{one_line, short, utc_time};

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
    /// reflog`), instead of before its latest move.
    #[arg(long = "to", value_name = "SEQ")]
    pub to: Option<u64>,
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
            (Some(next), _) => (before, after) = (None, Some(next)),
            (None, Some(last)) if full && after.is_none() => before = Some(last),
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

pub fn undo(r: &Remote, args: &UndoArgs) -> Result<i32> {
    let name = args.refname.as_deref().unwrap_or(r.target_ref);
    let entry = match args.to {
        // The newest entry at or below SEQ, which must be SEQ itself.
        Some(seq) => r
            .client
            .ref_log(Some(name), Some(seq.saturating_add(1)), 1)?
            .entries
            .into_iter()
            .next()
            .filter(|e| e.seq == seq)
            .ok_or_else(|| CliError::not_found(format!("{name} has no log entry {seq}")))?,
        None => r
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
            })?,
    };
    let current = r.client.get_ref(name)?.target;
    if args.to.is_none() && current != entry.new {
        // The log's newest entry should describe where the ref is now.
        return Err(CliError::lost_race(format!(
            "{name} moved while undoing it (now {}, log says {}); run `leep reflog {name}` \
             and retry",
            side(current),
            side(entry.new)
        )));
    }
    if current == entry.old {
        return Err(CliError::user(format!(
            "nothing to undo: {name} is already at {}",
            side(entry.old)
        )));
    }
    let resp = r
        .client
        .cas_ref(
            name,
            &CasRefRequest {
                expected: current,
                new: entry.old,
                operation: Some("undo".into()),
                message: Some(format!("undo of {}", entry.seq)),
            },
        )
        .map_err(|e| {
            // A protected ref never moves back, so the change has to be undone
            // by a new change that goes through review and signing.
            if e.kind() != ErrorKind::User
                || !e.is_server(error_code::NOT_FORWARD, NOT_FORWARD_MARKER)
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
        return Err(CliError::lost_race(format!(
            "{name} changed while undoing it (409 conflict, now {}); run `leep reflog {name}` \
             and retry",
            side(resp.current)
        )));
    }
    // The entry the undo wrote; a failed read only drops the exact redo hint.
    let undo_seq = r
        .client
        .ref_log(Some(name), None, 1)
        .ok()
        .and_then(|l| l.entries.into_iter().next())
        .filter(|e| e.operation == "undo" && e.old == current && e.new == entry.old)
        .map(|e| e.seq);
    if r.json {
        print_json(&serde_json::json!({
            "name": name, "from": current, "to": entry.old,
            "undone": entry.seq, "seq": undo_seq,
        }))?;
        return Ok(0);
    }
    match (current, entry.old) {
        (Some(from), Some(to)) => outln!("Moved {name} back: {} -> {}", short(from), short(to)),
        (Some(from), None) => outln!("Deleted {name} (was {})", short(from)),
        (None, Some(to)) => outln!("Recreated {name} at {}", short(to)),
        (None, None) => unreachable!("current == old returned above"),
    }
    match undo_seq {
        Some(seq) => outln!("To redo: leep undo {name} --to {seq}"),
        None => outln!("To redo: leep undo {name}"),
    }
    if name == r.target_ref && entry.old.is_some() {
        outln!("The working copy is unchanged; run `leep sync` to follow {name}.");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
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

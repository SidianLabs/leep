//! `leep watch [PATH...]`: coordination events as they happen (ADR 0099):
//! sessions starting, changing paths and ending (landed or abandoned), and
//! notes added, endorsed or superseded, on or around the paths given.
//!
//! It long-polls `GET /v1/events` from the tail (or `--after`), printing
//! one line per event until interrupted. Events carry no agent-written
//! text; the paths in them are agent-chosen names and are printed quoted
//! and escaped (`{:?}`). An expired cursor (the reader fell more than the
//! server's retention behind) is said and reading goes on from the oldest
//! event kept.

use std::time::Duration;

use clap::Args;
use leep_core::api::{EventEntry, EventFacts};
use leep_core::outln;

use super::session::word;
use super::Remote;
use crate::client::EventsRead;
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{short, utc_time};

/// How long each long-poll waits on the server.
const WAIT: Duration = Duration::from_secs(30);

#[derive(Args, Debug)]
pub struct WatchArgs {
    /// Only events on or around these files or directories (at most 16).
    pub paths: Vec<String>,
    /// Only events of this kind (session.started, session.paths,
    /// session.ended, note.added, note.endorsed, note.superseded);
    /// repeatable.
    #[arg(long = "kind", value_name = "KIND")]
    pub kinds: Vec<String>,
    /// Start after this cursor (from an earlier `--json` line) instead of
    /// now.
    #[arg(long, value_name = "CURSOR")]
    pub after: Option<String>,
    /// Print the events after `--after` and stop, instead of waiting.
    /// Without `--after` it starts now, so it only says the cursor to pass
    /// next time.
    #[arg(long)]
    pub once: bool,
}

/// What `--once` says on stderr when it stops: the cursor to resume from,
/// since without `--after` a one-shot read starts at the tail and can
/// print nothing at all.
fn once_hint(from_now: bool, printed: usize, next: &str, filtered: bool) -> String {
    let next = crate::fmt::one_line(next);
    let same = if filtered {
        " (with the same paths and --kind)"
    } else {
        ""
    };
    if from_now && printed == 0 {
        format!(
            "no events yet: without --after, --once starts now. Run `leep watch --once \
             --after {next}`{same} later to see what came since."
        )
    } else {
        format!("next: `leep watch --once --after {next}`{same}")
    }
}

fn unsupported(e: CliError) -> CliError {
    if e.kind() == ErrorKind::NotFound {
        return CliError::user(
            "this server keeps no events: it is older than ADR 0099, or runs with \
             --sessions off",
        );
    }
    e
}

/// What the server vouches for in an event, as words.
fn facts(f: &EventFacts) -> String {
    let mut out = Vec::new();
    if let Some(s) = &f.state {
        out.push(word(s));
    }
    if let Some(id) = &f.landed_as {
        out.push(format!("as {}", short(id)));
    }
    if let Some(o) = &f.origin {
        out.push(word(o));
    }
    if let Some(k) = &f.note_kind {
        out.push(word(k));
    }
    if let Some(t) = &f.trust {
        out.push(word(t));
    }
    if let Some(n) = f.superseded_by {
        out.push(format!("by note:{n}"));
    }
    out.join(" ")
}

/// One line: cursor, time, kind, subject, principal, facts, then the
/// paths quoted.
pub fn line(e: &EventEntry) -> String {
    let mut l = format!(
        "{}  {}  {}  {}  {}",
        crate::fmt::one_line(&e.cursor),
        utc_time(e.created),
        word(&e.kind.replace('.', "_")).replace('_', "."),
        word(&e.subject.replace(':', "_")).replace('_', ":"),
        word(&e.principal),
    );
    let f = facts(&e.facts);
    if !f.is_empty() {
        l.push_str("  ");
        l.push_str(&f);
    }
    if let Some(r) = &e.untrusted.ref_name {
        l.push_str(&format!("  on {r:?}"));
    }
    if !e.untrusted.paths.is_empty() {
        l.push_str(&format!("  {:?}", e.untrusted.paths));
    }
    l
}

pub fn watch(r: &Remote, a: &WatchArgs) -> Result<i32> {
    let mut base: Vec<(&str, String)> = Vec::new();
    for p in &a.paths {
        base.push(("paths", p.clone()));
    }
    for k in &a.kinds {
        base.push(("kinds", k.clone()));
    }
    let mut printed = 0usize;
    let mut after = match &a.after {
        Some(c) => c.clone(),
        None => match r
            .client
            .events(&base, Duration::ZERO)
            .map_err(unsupported)?
        {
            EventsRead::Page(p) => p.next,
            EventsRead::Expired(e) => e.oldest,
        },
    };
    loop {
        let mut q = base.clone();
        q.push(("after", after.clone()));
        let wait = if a.once { Duration::ZERO } else { WAIT };
        match r.client.events(&q, wait).map_err(unsupported)? {
            EventsRead::Page(p) => {
                printed += p.events.len();
                for e in &p.events {
                    if r.json {
                        outln!("{}", serde_json::to_string(e)?);
                    } else {
                        outln!("{}", line(e));
                    }
                }
                after = p.next;
                if a.once && !p.more {
                    let filtered = !a.paths.is_empty() || !a.kinds.is_empty();
                    eprintln!(
                        "{}",
                        once_hint(a.after.is_none(), printed, &after, filtered)
                    );
                    return Ok(0);
                }
            }
            EventsRead::Expired(e) => {
                eprintln!(
                    "the server no longer keeps events after {}; some were missed \
                     (see `leep who` for the state now). Going on from {}.",
                    crate::fmt::one_line(&after),
                    crate::fmt::one_line(&e.oldest)
                );
                after = e.oldest;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every server field of an event, and the cursor a hint repeats, is
    /// shown plainly.
    #[test]
    fn an_events_server_text_is_shown_plainly() {
        use crate::fmt::hostile::{assert_plain, TEXT};
        let h = TEXT;
        let e: EventEntry = serde_json::from_value(serde_json::json!({
            "cursor": h, "kind": h, "subject": h, "principal": h, "session": 3,
            "created": 0,
            "facts": {"state": h, "origin": h, "note_kind": h, "trust": h},
            "untrusted": {"paths": [h], "ref_name": h}
        }))
        .unwrap();
        assert_plain(&[line(&e)], 1);
        for from_now in [true, false] {
            assert_plain(&[once_hint(from_now, 0, h, false)], 1);
        }
    }

    #[test]
    fn once_from_now_says_the_cursor_to_resume_from() {
        let h = once_hint(true, 0, "e42", false);
        assert!(h.starts_with("no events yet"), "{h}");
        assert!(h.contains("leep watch --once --after e42"), "{h}");
        assert!(!h.contains("same paths"), "{h}");
        let h = once_hint(true, 0, "e42", true);
        assert!(h.contains("(with the same paths and --kind)"), "{h}");
    }

    #[test]
    fn once_after_a_cursor_says_the_next_one() {
        for (from_now, printed) in [(false, 0), (false, 3), (true, 2)] {
            let h = once_hint(from_now, printed, "e57", false);
            assert_eq!(
                h, "next: `leep watch --once --after e57`",
                "{from_now} {printed}"
            );
        }
    }

    #[test]
    fn lines_quote_agent_chosen_paths() {
        let e = EventEntry {
            cursor: "e7".into(),
            kind: "session.ended".into(),
            subject: "session:3".into(),
            principal: "ada".into(),
            session: Some(3),
            created: 0,
            facts: EventFacts {
                state: Some("landed".into()),
                ..Default::default()
            },
            untrusted: leep_core::api::EventText {
                paths: vec!["src/a\u{1b}[2J.rs".into()],
                ref_name: None,
            },
        };
        let l = line(&e);
        assert!(
            l.starts_with("e7  1970-01-01 00:00:00  session.ended  session:3  ada  landed"),
            "{l}"
        );
        assert!(!l.contains('\u{1b}'), "{l}");
        assert!(l.ends_with(r#"["src/a\u{1b}[2J.rs"]"#), "{l}");
    }
}

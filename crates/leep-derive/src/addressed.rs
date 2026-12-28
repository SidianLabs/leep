//! Notices addressed to their reader (ADR 0096 amendment, "Notices
//! addressed to you"): an open review request that names them, and a new
//! note another principal wrote on a path of their session. They ride on
//! `GET /v1/notices` beside the overlap notices, only when asked for, and
//! are not remembered as said by the server: the client shows each once.

use leep_core::api::{Notice, NoticeText, NOTE_NOTICE, REVIEW_REQUEST_NOTICE};
use leep_core::coord::{AnchorType, Note, NoteFilter, NoteState, Session};
use leep_core::review_request::ReviewRequest;
use leep_core::Result;

use crate::notices::{cut, NOTICE_TITLE_BYTES};
use crate::Repo;

/// Most notices of each kind (requests, notes) one answer carries.
pub const MAX_ADDRESSED: usize = 5;
/// A note is new for this long after it was written.
pub const NOTE_WINDOW_SECS: i64 = 24 * 3600;
/// The newest open notes read to find the ones on a session's paths: one
/// indexed listing, filtered here.
pub const RECENT_NOTES: usize = 200;

/// The notice for review request `r`, waiting for its reader.
pub fn request_notice(r: &ReviewRequest) -> Notice {
    Notice {
        item: Some(r.id),
        level: REVIEW_REQUEST_NOTICE.into(),
        session: None,
        principal: Some(r.requester.clone()),
        changeset: None,
        count: None,
        by: None,
        similarity: None,
        via: None,
        landed_on: None,
        stacked: None,
        untrusted: NoticeText {
            title: cut(r.message.lines().next().unwrap_or(""), NOTICE_TITLE_BYTES),
            path: None,
            other_path: None,
            task_key: None,
            paths: Vec::new(),
        },
    }
}

/// The notice for note `n`, written on `anchor`, which is or lies in the
/// reader's path `mine`.
pub fn note_notice(n: &Note, mine: &str) -> Notice {
    Notice {
        item: Some(n.id),
        level: NOTE_NOTICE.into(),
        session: None,
        principal: Some(n.principal.clone()),
        changeset: None,
        count: None,
        by: None,
        similarity: None,
        via: None,
        landed_on: None,
        stacked: None,
        untrusted: NoticeText {
            title: cut(&n.title, NOTICE_TITLE_BYTES),
            path: Some(mine.to_string()),
            other_path: Some(n.anchor.clone()),
            task_key: None,
            paths: Vec::new(),
        },
    }
}

/// `anchor` is `mine` or lies below it (`""` holds everything). A note on
/// a directory above `mine` is about more than my work and is not
/// addressed to me.
pub fn note_is_on(anchor: &str, mine: &str) -> bool {
    let a = anchor.trim_matches('/');
    let m = mine.trim_matches('/');
    m.is_empty() || a == m || a.strip_prefix(m).is_some_and(|r| r.starts_with('/'))
}

/// Of `notes` (newest first), those another principal than `s`'s wrote at
/// or after `since` on a path of `s` (claims first, then scope, then
/// touched paths), at most [`MAX_ADDRESSED`], as notices.
pub fn notes_for_session(s: &Session, notes: &[Note], since: i64) -> Vec<Notice> {
    let mut mine: Vec<&str> = s.claims.iter().map(String::as_str).collect();
    mine.extend(s.scope.iter().map(String::as_str));
    mine.extend(s.touched.iter().map(String::as_str));
    let mut out = Vec::new();
    for n in notes {
        if out.len() >= MAX_ADDRESSED {
            break;
        }
        if n.state != NoteState::Open
            || n.anchor_type != AnchorType::Path
            || n.created < since
            || n.principal == s.principal
        {
            continue;
        }
        if let Some(p) = mine.iter().find(|p| note_is_on(&n.anchor, p)) {
            out.push(note_notice(n, p));
        }
    }
    out
}

impl Repo {
    /// The notices for new notes on `s`'s paths ([`notes_for_session`]),
    /// from the newest [`RECENT_NOTES`] open notes. Nothing without notes
    /// or paths.
    pub async fn note_notices(&self, s: &Session, now: i64) -> Result<Vec<Notice>> {
        let Some(coord) = self.coord() else {
            return Ok(Vec::new());
        };
        if s.claims.is_empty() && s.scope.is_empty() && s.touched.is_empty() {
            return Ok(Vec::new());
        }
        let filter = NoteFilter {
            states: vec![NoteState::Open],
            limit: RECENT_NOTES,
            ..Default::default()
        };
        let notes = coord.list_notes(&filter).await?;
        Ok(notes_for_session(s, &notes, now - NOTE_WINDOW_SECS))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::coord::{NoteKind, NoteTrust, SessionOrigin, SessionState};

    fn session(claims: &[&str], scope: &[&str]) -> Session {
        Session {
            id: 1,
            principal: "me".into(),
            agent_session: "k".into(),
            agent_model: None,
            title: "t".into(),
            approach: String::new(),
            task_key: None,
            target_ref: None,
            base: None,
            head: None,
            origin: SessionOrigin::Declared,
            state: SessionState::Active,
            created: 0,
            last_seen: 0,
            ended: None,
            landed_as: None,
            scope: scope.iter().map(|s| s.to_string()).collect(),
            claims: claims.iter().map(|s| s.to_string()).collect(),
            touched: Vec::new(),
        }
    }

    fn note(id: u64, by: &str, anchor: &str, created: i64) -> Note {
        Note {
            id,
            kind: NoteKind::parse("finding").unwrap(),
            anchor_type: AnchorType::Path,
            anchor: anchor.into(),
            at_changeset: None,
            at_blob: None,
            lines: None,
            title: format!("note {id}"),
            body: "b".into(),
            principal: by.into(),
            agent_model: None,
            session_id: None,
            trust: NoteTrust::parse("agent").unwrap(),
            endorsed_by: None,
            endorsed_at: None,
            state: NoteState::Open,
            superseded_by: None,
            reported_by: None,
            reported_at: None,
            created,
            expires: None,
        }
    }

    #[test]
    fn notes_on_my_claims_and_below_my_scope_are_mine() {
        let s = session(&["src/session.rs"], &["crates/cli"]);
        let notes = vec![
            note(9, "zen-2", "src/session.rs", 100),
            note(8, "zen-2", "crates/cli/src/a.rs", 100),
            // Above my scope, beside it, mine, too old.
            note(7, "zen-2", "crates", 100),
            note(6, "zen-2", "crates/client", 100),
            note(5, "me", "src/session.rs", 100),
            note(4, "zen-2", "src/session.rs", 10),
        ];
        let got = notes_for_session(&s, &notes, 50);
        let ids: Vec<_> = got.iter().map(|n| n.item.unwrap()).collect();
        assert_eq!(ids, vec![9, 8]);
        assert_eq!(got[0].level, "note");
        assert_eq!(got[0].untrusted.path.as_deref(), Some("src/session.rs"));
        assert_eq!(got[1].untrusted.path.as_deref(), Some("crates/cli"));
        assert_eq!(
            got[1].untrusted.other_path.as_deref(),
            Some("crates/cli/src/a.rs")
        );
        assert!(got.iter().all(Notice::is_addressed));
        assert!(got.iter().all(|n| !n.stops_land(&["src/session.rs"])));
    }

    #[test]
    fn at_most_a_few_notes_and_none_without_paths() {
        let s = session(&["a"], &[]);
        let notes: Vec<_> = (0..20).map(|i| note(100 - i, "x", "a", 1)).collect();
        assert_eq!(notes_for_session(&s, &notes, 0).len(), MAX_ADDRESSED);
        assert!(notes_for_session(&session(&[], &[]), &notes, 0).is_empty());
    }
}

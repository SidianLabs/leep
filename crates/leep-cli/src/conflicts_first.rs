//! After a land refused for review: whether it would also conflict, asked
//! once of a server that answers it (`conflicts_first` of `POST
//! /v1/land/check`, ADR 0060, amendment of 2026-12-27), so the conflicts
//! are fixed before a review is asked for, not after. Within [`BOUND`],
//! writing nothing; for `leep land`, `leep land --squash` and leep-mcp.

use std::sync::mpsc;
use std::time::Duration;

use leep_core::api::{
    LandCheckRefused, LandCheckRequest, LandRequest, LandResponse,
    FEATURE_LAND_CHECK_CONFLICTS_FIRST,
};
use leep_core::ChangesetId;

use crate::client::Client;

/// The most a refused land waits for the check: it already has its
/// answer, and a busy or slow server must not hold it up.
pub const BOUND: Duration = Duration::from_secs(8);

/// What the check found.
pub enum Found {
    /// The server does not answer it, or the land would not also conflict:
    /// the refusal is said as before.
    Nothing,
    /// The land would also conflict: the check's conflicts answer, and the
    /// refusal as the check found it.
    Conflicts {
        answer: LandResponse,
        refused: LandCheckRefused,
    },
    /// Asked of a server that answers it, with no answer: why.
    NotAnswered(String),
}

enum Step {
    Asked,
    Done(Found),
}

/// Ask whether the refused land of `cs` onto `target` would also conflict.
/// Only of a server that lists the feature (as the client last heard, else
/// asked), once, without waiting out a busy server, within [`BOUND`].
pub fn check(client: &Client, cs: ChangesetId, target: &str) -> Found {
    let client = client.clone().with_refusal_retries(false);
    let target = target.to_string();
    let (tx, rx) = mpsc::channel();
    // Not waited for past the bound: it ends with the command.
    std::thread::spawn(move || {
        let known = crate::skew::seen()
            .map(|i| i.features)
            .filter(|f| !f.is_empty());
        let features = match known {
            Some(f) => f,
            None => client.server_features().unwrap_or_default(),
        };
        if !features
            .iter()
            .any(|f| f == FEATURE_LAND_CHECK_CONFLICTS_FIRST)
        {
            let _ = tx.send(Step::Done(Found::Nothing));
            return;
        }
        let _ = tx.send(Step::Asked);
        let found = match client.land_check(&LandCheckRequest {
            land: LandRequest {
                changeset: cs,
                target_ref: target,
                create: Some(false),
                land_id: None,
            },
            squash: None,
            conflicts_first: true,
        }) {
            Ok(reply) => match (reply.answer, reply.refused) {
                (answer @ LandResponse::Conflicts { .. }, Some(refused)) => {
                    Found::Conflicts { answer, refused }
                }
                _ => Found::Nothing,
            },
            // Too busy or too slow to answer: said, like any failure.
            Err(e) if matches!(e.http_status(), Some(408 | 429)) => {
                Found::NotAnswered(e.message().to_string())
            }
            // The refusal again: nothing more to say.
            Err(e) if e.http_status().is_some_and(|s| (400..500).contains(&s)) => Found::Nothing,
            Err(e) => Found::NotAnswered(e.message().to_string()),
        };
        let _ = tx.send(Step::Done(found));
    });
    let deadline = std::time::Instant::now() + BOUND;
    let mut asked = false;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(Step::Asked) => asked = true,
            Ok(Step::Done(found)) => return found,
            Err(_) if asked => {
                return Found::NotAnswered(format!("no answer within {}s", BOUND.as_secs()))
            }
            // Still finding out whether the server answers the question at
            // all: it may not, so nothing is said.
            Err(_) => return Found::Nothing,
        }
    }
}

/// The line a refused land adds when the check got no answer.
pub fn not_answered_line(why: &str) -> String {
    format!(
        "(whether it would also conflict was not checked: {})",
        crate::fmt::one_line(why)
    )
}

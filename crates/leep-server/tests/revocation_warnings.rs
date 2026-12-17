//! What a load says about `signed.revoked` entries that revoke nothing. Alone
//! in its test binary for the reason `request_log.rs` gives.

use std::sync::{Arc, Mutex};

use leep_server::auth::hash_token;
use leep_server::reload::{ConfigHandle, ReloadSources};

/// Collects what a `tracing` subscriber writes.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    /// The lines about revocations since the last call.
    fn take(&self) -> Vec<String> {
        let text = String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap();
        let said = text.lines().filter(|l| l.contains("signed.revoked"));
        said.map(str::to_string).collect()
    }
}

#[test]
fn every_load_counts_and_logs_the_revocations_that_cannot_match() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tokens.json");
    let (_, public) = leep_server::signed::generate_key().unwrap();
    let put = |revoked: &[&str]| {
        let tokens = serde_json::json!({
            "tokens": [{ "name": "ci", "role": "write", "hash": hash_token("t1") }],
            "signed": { "keys": { "k1": public }, "revoked": revoked },
        });
        std::fs::write(&file, tokens.to_string()).unwrap();
    };
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let prom = recorder.handle();
    let count = |n: usize| {
        let text = prom.render();
        let want = format!("leep_revocations_unmatchable {n}\n");
        assert!(text.contains(&want), "{want}: {text}");
    };
    let log = Captured::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();

    let id = "0123456789abcdef0123456789abcdef";
    let by_id = format!("jti:{id}");
    // Two that nothing can match, and an id without its prefix, which is
    // only a warning.
    put(&["Alice", "bob ", "carol", id]);
    tracing::subscriber::with_default(subscriber, || {
        metrics::with_local_recorder(&recorder, || {
            let sources = ReloadSources {
                tokens_file: Some(file.clone()),
                ..Default::default()
            };
            let handle = ConfigHandle::load(sources).unwrap();
            count(2);
            let said = log.take();
            assert_eq!(said.len(), 3, "{said:?}");
            for (line, want) in said.iter().zip(["\"alice\"", "\"bob\"", by_id.as_str()]) {
                assert!(line.contains(want), "{want}: {line}");
            }

            put(&["alice", "bob", "carol", &by_id]);
            handle.reload().unwrap();
            count(0);
            assert_eq!(log.take(), Vec::<String>::new());

            put(&["Alice"]);
            handle.reload().unwrap();
            count(1);
            assert_eq!(log.take().len(), 1);
        });
    });
}

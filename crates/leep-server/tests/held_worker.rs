//! The watch on the runtime's workers, against a worker held on purpose
//! among busy ones, steady short polls and parked workers. Alone in its test
//! binary: the warning is caught by a global subscriber, the metrics by a
//! global recorder.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
    /// The lines about held workers so far.
    fn holds(&self) -> Vec<String> {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        let said = text.lines().filter(|l| l.contains(" was held for "));
        said.map(str::to_string).collect()
    }
}

/// The number a field of the line gives.
fn field(line: &str, name: &str) -> f64 {
    let at = line
        .find(&format!(" {name}="))
        .unwrap_or_else(|| panic!("{name}: {line}"));
    let value = line[at + name.len() + 2..].split(' ').next().unwrap();
    value.parse().unwrap_or_else(|_| panic!("{name}: {line}"))
}

fn spin(d: Duration) {
    let end = Instant::now() + d;
    while Instant::now() < end {
        std::hint::spin_loop();
    }
}

/// Tasks that poll for 50 us and yield, on every worker, until `until`.
fn short_polls(until: Instant) -> Vec<tokio::task::JoinHandle<()>> {
    (0..64)
        .map(|_| {
            tokio::spawn(async move {
                while Instant::now() < until {
                    spin(Duration::from_micros(50));
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect()
}

#[test]
fn a_held_worker_is_one_warning_and_short_polls_or_parked_workers_none() {
    let log = Captured::default();
    let writer = log.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    )
    .unwrap();
    let prom = metrics_exporter_prometheus::PrometheusBuilder::new()
        .install_recorder()
        .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        leep_server::stall::spawn_stall_watch();

        // Every worker busy with short polls, then every worker parked.
        for t in short_polls(Instant::now() + Duration::from_millis(2_500)) {
            t.await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert_eq!(log.holds(), Vec::<String>::new());

        // One worker held 1.5 s while the others run short polls. A stop of
        // the whole process during it restarts the watch: one more try.
        for _ in 0..2 {
            let until = Instant::now() + Duration::from_millis(2_500);
            let mut tasks = short_polls(until);
            tokio::time::sleep(Duration::from_millis(200)).await;
            tasks.push(tokio::spawn(async { spin(Duration::from_millis(1_500)) }));
            for t in tasks {
                t.await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            if !log.holds().is_empty() {
                break;
            }
        }
    });
    let said = log.holds();
    assert_eq!(said.len(), 1, "{said:#?}");
    let line = &said[0];
    assert!(line.contains(" WARN "), "{line}");
    assert!(
        line.contains(" of 4 of the async runtime was held for "),
        "{line}"
    );
    // The hold, less a sample's interval at either end.
    assert!(field(line, "held_s") >= 1.2, "{line}");
    assert!(field(line, "worker") < 4.0, "{line}");

    let text = prom.render();
    assert!(text.contains("leep_worker_holds_total 1\n"), "{text}");
    assert!(text.contains("leep_worker_held_seconds 0\n"), "{text}");
}

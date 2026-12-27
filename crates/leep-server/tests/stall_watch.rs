//! The stall watch, against a runtime blocked on purpose and one under load.
//! Alone in its test binary: the warning is written on the runtime's worker,
//! so it is caught by a global subscriber, and the metrics by a global
//! recorder.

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
    /// The stall warnings so far, of any kind. A shared runner may stop
    /// the whole process for a second at any time, which is truly a
    /// `process` or `thread` stall; the test judges only `runtime` ones.
    fn stalls(&self) -> Vec<String> {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        let said = text.lines().filter(|l| l.contains("leep_server::stall:"));
        said.map(str::to_string).collect()
    }

    fn runtime_stalls(&self) -> Vec<String> {
        let said = self.stalls().into_iter();
        said.filter(|l| l.contains("late=\"runtime\"")).collect()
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

/// Some work that yields often, as a server's requests do.
async fn busy(until: Instant) {
    let mut x = 0u64;
    while Instant::now() < until {
        for i in 0..2_000u64 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(i);
        }
        std::hint::black_box(x);
        tokio::task::yield_now().await;
    }
}

#[test]
fn a_blocked_worker_is_one_warning_naming_the_runtime_and_load_is_none() {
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
    // One worker, so blocking it blocks the runtime.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        leep_server::stall::spawn_stall_watch();

        // Under load: tasks that yield, and blocking work on its own pool.
        let until = Instant::now() + Duration::from_secs(3);
        let mut tasks = Vec::new();
        for _ in 0..64 {
            tasks.push(tokio::spawn(busy(until)));
        }
        for _ in 0..4 {
            tasks.push(tokio::spawn(async move {
                while Instant::now() < until {
                    tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(50)))
                        .await
                        .unwrap();
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(log.runtime_stalls(), Vec::<String>::new());

        // The only worker blocked for 1.5 s. If the machine stopped the
        // whole process meanwhile, the line truly says so: one more try.
        for _ in 0..2 {
            let before = log.stalls().len();
            tokio::spawn(async { std::thread::sleep(Duration::from_millis(1_500)) })
                .await
                .unwrap();
            // The warning comes once the runtime has ticked and settled.
            let deadline = Instant::now() + Duration::from_secs(30);
            while log.stalls().len() == before && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            if !log.runtime_stalls().is_empty() {
                break;
            }
        }
    });
    let said = log.runtime_stalls();
    assert_eq!(said.len(), 1, "{:#?}", log.stalls());
    let line = &said[0];
    assert!(line.contains(" WARN "), "{line}");
    assert!(
        line.contains("the async runtime stood still for "),
        "{line}"
    );
    // At least the block, less the tick it may have begun after.
    assert!(field(line, "stall_s") >= 1.4, "{line}");
    // The thread ran meanwhile, and saw the runtime miss its ticks.
    assert!(
        field(line, "runtime_silent_seen_by_thread_s") > 0.0,
        "{line}"
    );
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    for field in [
        "resident_bytes=",
        "malloc_used_bytes=",
        "malloc_free_bytes=",
    ] {
        assert!(line.contains(field), "{field}: {line}");
    }

    let text = prom.render();
    // Process and thread stalls are the machine's, and may happen.
    for want in [
        "leep_stalls_total{late=\"runtime\"} 1\n",
        "leep_stalls_total{late=\"process\"} ",
        "leep_stalls_total{late=\"thread\"} ",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
    // Both clocks' ticks were recorded, the thread's through the runtime.
    for clock in ["runtime", "thread"] {
        let count = text
            .lines()
            .find_map(|l| {
                l.strip_prefix(&format!(
                    "leep_tick_lateness_seconds_count{{clock=\"{clock}\"}} "
                ))
            })
            .unwrap_or_else(|| panic!("{clock}: {text}"));
        assert!(count.parse::<u64>().unwrap() > 10, "{clock}: {count}");
    }
}

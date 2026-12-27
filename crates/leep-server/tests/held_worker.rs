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

/// Tasks that poll for 50 us and sleep 2 ms, until `until`: the workers
/// stay in use and leave the machine's CPUs room, for the watch thread too.
fn light_polls(until: Instant) -> Vec<tokio::task::JoinHandle<()>> {
    (0..8)
        .map(|_| {
            tokio::spawn(async move {
                while Instant::now() < until {
                    spin(Duration::from_micros(50));
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
        })
        .collect()
}

/// The figures of a rendered summary or histogram `name{label}`: its sum,
/// its count and its largest value (quantile 1), as rendered.
fn summary(text: &str, name: &str, label: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with(name) && l.contains(label))
        .filter(|l| l.contains("_sum") || l.contains("_count") || l.contains("quantile=\"1\""))
        .collect();
    lines.join("; ")
}

/// The largest value of the gauge `name` in a render.
fn gauge(text: &str, name: &str) -> f64 {
    text.lines()
        .find_map(|l| l.strip_prefix(&format!("{name} ")))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0.0)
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
    // The longest hold in progress the gauge showed, sampled from a
    // thread of its own while the runtime runs.
    let longest_seen = Arc::new(Mutex::new(0f64));
    let sampling = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let sampler = {
        let (prom, longest, on) = (prom.clone(), longest_seen.clone(), sampling.clone());
        std::thread::spawn(move || {
            while on.load(std::sync::atomic::Ordering::Relaxed) {
                let g = gauge(&prom.render(), "leep_worker_held_seconds");
                let mut l = longest.lock().unwrap();
                *l = l.max(g);
                drop(l);
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let before = rt.block_on(async {
        leep_server::stall::spawn_stall_watch();

        // Every worker busy with short polls, then every worker parked. A
        // runner that did not run a worker for a second gave a true hold:
        // one more try.
        let mut quiet = false;
        for _ in 0..2 {
            let before = log.holds().len();
            for t in short_polls(Instant::now() + Duration::from_millis(2_500)) {
                t.await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            if log.holds().len() == before {
                quiet = true;
                break;
            }
        }
        assert!(quiet, "{:#?}", log.holds());

        let lateness_before = prom.render();
        // One worker held 2 s while the others run light polls, which
        // leave the watch thread a CPU; 1.2 s is wanted, so a late first or
        // last sample does not decide it. A stop of the whole process
        // during it shortens the hold: one more try.
        let before = log.holds().len();
        for _ in 0..2 {
            let until = Instant::now() + Duration::from_millis(3_000);
            let mut tasks = light_polls(until);
            tokio::time::sleep(Duration::from_millis(200)).await;
            tasks.push(tokio::spawn(async { spin(Duration::from_millis(2_000)) }));
            for t in tasks {
                t.await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            // A first reading short of 1.2 s gets the second try too.
            if log.holds()[before..]
                .iter()
                .any(|l| field(l, "held_s") >= 1.2)
            {
                break;
            }
        }
        (before, lateness_before)
    });
    sampling.store(false, std::sync::atomic::Ordering::Relaxed);
    sampler.join().unwrap();
    let (before, lateness_before) = before;
    let all = log.holds();
    let said = &all[before..];
    // The held worker's line; a runner may add true ones of its own.
    let line = said.iter().find(|l| field(l, "held_s") >= 1.2);
    let line = line.unwrap_or_else(|| {
        let after = prom.render();
        let name = "leep_tick_lateness_seconds";
        panic!(
            "no hold of 1.2 s or more said: {all:#?}\n\
             the thread's tick lateness before the held worker: {}\n\
             and after it: {}\n\
             CPUs available: {:?}\n\
             longest leep_worker_held_seconds seen: {}",
            summary(&lateness_before, name, "clock=\"thread\""),
            summary(&after, name, "clock=\"thread\""),
            std::thread::available_parallelism().map(|n| n.get()),
            *longest_seen.lock().unwrap(),
        )
    });
    assert!(line.contains(" WARN "), "{line}");
    assert!(
        line.contains(" of 4 of the async runtime was held for "),
        "{line}"
    );
    // The hold, less a sample's interval at either end.
    assert!(field(line, "held_s") >= 1.2, "{line}");
    assert!(field(line, "worker") < 4.0, "{line}");

    let text = prom.render();
    let counted = format!("leep_worker_holds_total {}\n", all.len());
    assert!(text.contains(&counted), "{counted}: {text}");
    assert!(text.contains("leep_worker_held_seconds 0\n"), "{text}");
}

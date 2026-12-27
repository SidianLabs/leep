//! Checks `scripts/perf-ratio.sh` around a p99 alarm: it runs at most one
//! extra pair, passes the third pair to `leep-perf-compare`, and exits with
//! the final verdict. The server runs are replaced by `LEEP_PERF_RUN_CMD`,
//! which writes made-up results.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/perf-ratio.sh");

fn write_exec(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Bench {
    dir: PathBuf,
}

impl Bench {
    /// A bench whose runs report these swarm sync p99s, by run name, and
    /// whose judge is `compare` (the real binary when `None`).
    fn new(name: &str, sync: &[(&str, f64)], compare: Option<&str>) -> Bench {
        let dir =
            std::env::temp_dir().join(format!("leep-perf-ratio-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["base", "pr", "out"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let idle = "#!/bin/sh\nexit 0\n";
        write_exec(&dir.join("base/leep-server"), idle);
        for b in ["leep-server", "leep-land-bench", "leep-swarm"] {
            write_exec(&dir.join("pr").join(b), idle);
        }
        let judge = dir.join("pr/leep-perf-compare");
        match compare {
            Some(body) => write_exec(&judge, body),
            None => {
                std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_leep-perf-compare"), &judge).unwrap()
            }
        }
        let values: String = sync.iter().map(|(n, v)| format!("{n} {v}\n")).collect();
        std::fs::write(dir.join("values"), values).unwrap();
        write_exec(
            &dir.join("run.sh"),
            &format!(
                r#"#!/bin/sh
set -e
echo "$1 $3" >> {root}/runs.log
v=$(grep "^$1 " {root}/values | cut -d' ' -f2)
printf '[{{"lands_per_s": 100}}]' > "$2/land.json"
printf '{{"lands_per_s": 50, "ops": {{"sync": {{"p99_ms": %s}}}}}}' "$v" > "$2/swarm.json"
"#,
                root = dir.display()
            ),
        );
        Bench { dir }
    }

    /// Runs the script; its exit status, the runs it made (each with the
    /// server it used: `base` or `pr`) and its output.
    fn run(&self) -> (i32, Vec<String>, String) {
        let out = Command::new("bash")
            .arg(SCRIPT)
            .args(["--pg", "postgres://unused/postgres", "--base"])
            .arg(self.dir.join("base"))
            .arg("--pr")
            .arg(self.dir.join("pr"))
            .arg("--out")
            .arg(self.dir.join("out"))
            .env("LEEP_PERF_RUN_CMD", self.dir.join("run.sh"))
            .env_remove("GITHUB_STEP_SUMMARY")
            .env_remove("GITHUB_ACTIONS")
            .output()
            .expect("run perf-ratio.sh");
        let runs = std::fs::read_to_string(self.dir.join("runs.log")).unwrap_or_default();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let (base, pr) = (self.dir.join("base"), self.dir.join("pr"));
        let runs = runs
            .lines()
            .map(|l| {
                let (name, bin) = l.split_once(' ').unwrap();
                let side = match Path::new(bin) {
                    b if b == base => "base",
                    b if b == pr => "pr",
                    b => panic!("{name} ran {}", b.display()),
                };
                format!("{name} {side}")
            })
            .collect();
        (out.status.code().unwrap_or(-1), runs, text)
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const FIRST: [(&str, f64); 5] = [
    ("w0", 3.0),
    ("a1", 3.0),
    ("b1", 10.0),
    ("a2", 4.0),
    ("b2", 10.0),
];
/// Each run and the server it must use: the base for the warm-up and A.
const ALL: [&str; 7] = [
    "w0 base", "a1 base", "b1 pr", "a2 base", "b2 pr", "a3 base", "b3 pr",
];

#[test]
fn a_p99_alarm_runs_one_more_pair_and_a_calm_one_clears_it() {
    let b = Bench::new(
        "calm",
        &[&FIRST[..], &[("a3", 4.0), ("b3", 3.0)]].concat(),
        None,
    );
    let (code, runs, out) = b.run();
    assert_eq!(code, 0, "{out}");
    assert_eq!(runs, ALL, "{out}");
    assert!(out.contains("alarm: measuring a third pair"), "{out}");
    assert!(
        out.contains("| swarm sync p99 | 3 | 3, 4, 4 | 10, 10, 3 |"),
        "{out}"
    );
    assert!(
        out.contains("pass (alarm not confirmed by a third pair)"),
        "{out}"
    );
}

#[test]
fn a_p99_alarm_the_third_pair_confirms_fails() {
    let b = Bench::new(
        "slow",
        &[&FIRST[..], &[("a3", 4.0), ("b3", 10.0)]].concat(),
        None,
    );
    let (code, runs, out) = b.run();
    assert_eq!(code, 1, "{out}");
    assert_eq!(runs, ALL, "{out}");
    assert!(out.contains("confirmed by a third pair"), "{out}");
}

#[test]
fn a_judge_that_asks_again_after_the_third_pair_stops_the_script() {
    let b = Bench::new(
        "again",
        &[&FIRST[..], &[("a3", 3.0), ("b3", 3.0)]].concat(),
        Some("#!/bin/sh\nexit 3\n"),
    );
    let (code, runs, out) = b.run();
    assert_eq!(code, 2, "{out}");
    assert_eq!(runs, ALL, "{out}");
    assert!(
        out.contains("asked for another pair after the third"),
        "{out}"
    );
}

#[test]
fn no_alarm_or_another_failure_runs_no_extra_pair() {
    for (status, judge) in [(0, "#!/bin/sh\nexit 0\n"), (1, "#!/bin/sh\nexit 1\n")] {
        let b = Bench::new(&format!("plain{status}"), &FIRST, Some(judge));
        let (code, runs, out) = b.run();
        assert_eq!(code, status, "{out}");
        assert_eq!(runs, &ALL[..5], "{out}");
    }
}

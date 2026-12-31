//! Helpers for driving the real `leep-server`, `leep` and `leep-git` binaries.

#![allow(dead_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Tests spawn many processes; running them one at a time keeps timings stable.
pub fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Held while a process starts, and only then. Where there is no `pipe2`
/// (macOS), the standard library makes a child's pipe and only then marks
/// it close-on-exec, and its `posix_spawn` closes no other descriptors: a
/// process another thread starts in between inherits the pipe's write
/// end, and the command reading that pipe waits until the other process
/// ends, long after its own exit. Tests start processes from several
/// threads, and libtest runs the tests of one file in parallel threads, so
/// every process start in these tests goes through [`StartLocked`]; the
/// harness test `every_process_start_takes_the_start_lock` keeps it so.
pub fn start_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts under [`start_lock`].
pub trait StartLocked {
    /// `spawn()` under [`start_lock`]. When it returns, the child's ends of
    /// its pipes are closed here and ours are close-on-exec.
    fn spawn_locked(&mut self) -> std::io::Result<Child>;
    /// `output()`, started under [`start_lock`]: stdin empty, stdout and
    /// stderr captured, as `output` sets them by default (any other setting
    /// is replaced).
    fn output_locked(&mut self) -> std::io::Result<Output>;
    /// `status()`, started under [`start_lock`].
    fn status_locked(&mut self) -> std::io::Result<std::process::ExitStatus>;
}

impl StartLocked for Command {
    fn spawn_locked(&mut self) -> std::io::Result<Child> {
        let _one = start_lock();
        self.spawn()
    }

    fn output_locked(&mut self) -> std::io::Result<Output> {
        self.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_locked()?
            .wait_with_output()
    }

    fn status_locked(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.spawn_locked()?.wait()
    }
}

/// What `ps` says of process `pid`, for a report of a command that did not
/// end: alive, exited but not reaped (so its output is held open by
/// another process that inherited it), or gone.
pub fn process_state(pid: u32) -> String {
    if cfg!(not(unix)) {
        return format!("process {pid}: state unknown here");
    }
    let mut c = Command::new("ps");
    c.args(["-o", "stat=", "-p", &pid.to_string()]);
    let o = match c.output_locked() {
        Ok(o) => o,
        Err(e) => return format!("process {pid}: ps failed: {e}"),
    };
    let st = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
    match st.chars().next() {
        // `ps -p` of a missing process exits 1 too, but says nothing.
        None if !o.status.success() && !err.is_empty() => {
            format!("process {pid}: ps failed ({}): {err}", o.status)
        }
        None => format!("process {pid}: gone (exited and reaped)"),
        Some('Z') => format!(
            "process {pid}: exited, not reaped yet: its output is still open, \
             held by a process that inherited it"
        ),
        Some(_) => format!("process {pid}: still running (ps state {st})"),
    }
}

/// A workspace binary for the tests to run: in `LEEP_E2E_BIN_DIR` when that
/// is set (binaries built beforehand, e.g. by CI), else in the test
/// executable's profile directory (`target/<profile>/<name>`).
///
/// In the second case the workspace is built first, once per test process,
/// with the `cargo` running the tests: `cargo test` builds only the
/// binaries of the packages it tests, so under `cargo test -p leep-e2e`
/// they were missing (or left from an older build and silently stale).
/// The build is `cargo test --workspace --no-run`, not `cargo build` of the
/// binaries: that resolves features as a workspace test run does, so under
/// `cargo test --workspace` it is a no-op, where a `cargo build -p ...`
/// rebuilt the binaries with other features and the next workspace build
/// rebuilt them back.
pub fn bin(name: &str) -> PathBuf {
    assert!(
        BINARIES.iter().any(|(b, _)| *b == name),
        "`{name}` is not in common::BINARIES: add it there, with its package"
    );
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Some(dir) = std::env::var_os("LEEP_E2E_BIN_DIR") {
        let dir = PathBuf::from(dir);
        // All of them at the first use, so a run never stops part way
        // through for a binary nobody built.
        static CHECKED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
        if let Err(e) = CHECKED.get_or_init(|| check_bin_dir(&dir)) {
            panic!("{e}");
        }
        return dir.join(&file);
    }
    let exe = std::env::current_exe().expect("current_exe");
    // target/<profile>/deps/<test-exe>  ->  target/<profile>/<name>
    let profile_dir = exe
        .parent()
        .and_then(Path::parent)
        .expect("test executable has no profile directory");
    if let Err(e) = build_workspace(profile_dir) {
        panic!("binary `{name}`: {e}");
    }
    let path = profile_dir.join(&file);
    assert!(
        path.is_file(),
        "binary `{name}` not found at {} after building the workspace",
        path.display()
    );
    path
}

/// Every binary the e2e tests run, with the package that builds it. `bin`
/// refuses a name not here, so the list stays whole.
pub const BINARIES: &[(&str, &str)] = &[
    ("leep", "leep-cli"),
    ("leep-server", "leep-server"),
    ("leep-git", "leep-git"),
    ("leep-mcp", "leep-mcp"),
    ("leep-soak", "leep-soak"),
];

/// The command that builds every binary in [`BINARIES`].
pub fn build_command() -> String {
    let mut c = "cargo build".to_string();
    for (_, pkg) in BINARIES {
        c += &format!(" -p {pkg}");
    }
    c
}

/// The binaries of [`BINARIES`] missing from `dir`.
pub fn missing_binaries(dir: &Path) -> Vec<&'static str> {
    BINARIES
        .iter()
        .map(|(b, _)| *b)
        .filter(|b| {
            !dir.join(format!("{b}{}", std::env::consts::EXE_SUFFIX))
                .is_file()
        })
        .collect()
}

/// `Err` naming every binary missing from `LEEP_E2E_BIN_DIR`, and how to
/// build them all.
pub fn check_bin_dir(dir: &Path) -> Result<(), String> {
    let missing = missing_binaries(dir);
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "LEEP_E2E_BIN_DIR={} lacks {}: the e2e tests run all of {}. Build them first with \
         `{}` (add --release for a release directory), or unset LEEP_E2E_BIN_DIR to have \
         the tests build the workspace themselves",
        dir.display(),
        missing.join(", "),
        BINARIES
            .iter()
            .map(|(b, _)| *b)
            .collect::<Vec<_>>()
            .join(", "),
        build_command()
    ))
}

/// `cargo test --workspace --no-run` into `profile_dir`, once per process.
/// Without `cargo` (a test binary run by hand) the binaries must already be
/// there.
fn build_workspace(profile_dir: &Path) -> Result<(), String> {
    static BUILT: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let Some(cargo) = std::env::var_os("CARGO") else {
                return Ok(());
            };
            // target/<profile> or target/<triple>/<profile>.
            let profile = profile_dir
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let mut target_dir = profile_dir.parent().unwrap();
            let mut triple = None;
            if !target_dir.join("CACHEDIR.TAG").exists() {
                if let (Some(t), Some(up)) = (target_dir.file_name(), target_dir.parent()) {
                    if up.join("CACHEDIR.TAG").exists() {
                        triple = Some(t.to_string_lossy().into_owned());
                        target_dir = up;
                    }
                }
            }
            let mut cmd = Command::new(cargo);
            cmd.current_dir(env!("CARGO_MANIFEST_DIR"))
                .args(["test", "--workspace", "--no-run", "--quiet"])
                .env("CARGO_TARGET_DIR", target_dir);
            // What cargo set for running this test, not what the user set:
            // build scripts track some of it (`ring` reruns when
            // CARGO_MANIFEST_DIR changes), so passing it on made this
            // build, and the next ordinary one, recompile a dozen crates.
            for (k, _) in std::env::vars_os() {
                let k = k.to_string_lossy();
                if k.starts_with("CARGO_PKG_")
                    || k.starts_with("CARGO_BIN_EXE_")
                    || [
                        "CARGO_MANIFEST_DIR",
                        "CARGO_MANIFEST_PATH",
                        "CARGO_MANIFEST_LINKS",
                        "CARGO_CRATE_NAME",
                        "CARGO_BIN_NAME",
                        "CARGO_PRIMARY_PACKAGE",
                        "CARGO_TARGET_TMPDIR",
                        "CARGO_RUSTC_CURRENT_DIR",
                        "OUT_DIR",
                    ]
                    .contains(&k.as_ref())
                {
                    cmd.env_remove(k.as_ref());
                }
            }
            match profile.as_str() {
                "debug" => {}
                "release" => {
                    cmd.arg("--release");
                }
                other => {
                    cmd.args(["--profile", other]);
                }
            }
            if let Some(t) = triple {
                cmd.args(["--target", &t]);
            }
            let out = cmd
                .output_locked()
                .map_err(|e| format!("running `cargo test --no-run`: {e}"))?;
            if out.status.success() {
                Ok(())
            } else {
                Err(format!(
                    "`cargo test --workspace --no-run` failed:\n{}",
                    String::from_utf8_lossy(&out.stderr)
                ))
            }
        })
        .clone()
}

/// A port nothing listens on just now. Not for a server's own port: the
/// port may be taken before the server binds it (start the server on port
/// 0 instead, [`Server::start`]); for a port that must stay unreachable,
/// or a second address a test only names.
pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .unwrap()
        .port()
}

/// Where the server and `leep-git` keep their state.
pub struct Stores {
    pub meta: String,
    pub blobs: String,
}

impl Stores {
    pub fn sqlite(dir: &Path) -> Stores {
        Stores::with_meta(
            dir,
            format!("sqlite://{}?mode=rwc", dir.join("meta.db").display()),
        )
    }

    pub fn with_meta(dir: &Path, meta: String) -> Stores {
        // `leep-git` does not create parent directories the way the server does.
        fs::create_dir_all(dir.join("blobs")).unwrap();
        Stores {
            meta,
            blobs: format!("file://{}", dir.join("blobs").display()),
        }
    }
}

/// A running `leep-server`; killed on drop.
pub struct Server {
    child: Option<Child>,
    pub addr: SocketAddr,
    pub url: String,
    /// Where `--metrics-listen` bound, read from the server's own log, so
    /// a test can pass `127.0.0.1:0` for it.
    pub metrics_addr: Option<SocketAddr>,
    log: PathBuf,
    /// The log, open: a test that deletes its folder before the server is
    /// dropped (a struct holding the folder first) can still print it.
    log_file: Option<fs::File>,
}

impl Server {
    /// A server on a port of its own: it listens on port 0 and the helper
    /// reads the port it got from its log.
    pub fn start(stores: &Stores, log_dir: &Path) -> Server {
        Self::start_on(0, stores, log_dir)
    }

    /// A server on `port` (0: any). A test restarting a server passes the
    /// port the one before had; if that is taken now, this fails with the
    /// server's bind error.
    pub fn start_on(port: u16, stores: &Stores, log_dir: &Path) -> Server {
        Self::start_with(port, stores, log_dir, &[])
    }

    /// Start with extra `leep-server` arguments (for example signing flags).
    pub fn start_with(port: u16, stores: &Stores, log_dir: &Path, extra: &[&str]) -> Server {
        Self::start_logged(port, stores, log_dir, extra, "warn")
    }

    /// [`start_with`](Self::start_with), logging what `rust_log` (a
    /// `RUST_LOG` filter) lets through, for a test that reads the log.
    pub fn start_logged(
        port: u16,
        stores: &Stores,
        log_dir: &Path,
        extra: &[&str],
        rust_log: &str,
    ) -> Server {
        Self::try_start_logged(port, stores, log_dir, extra, rust_log)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// A server whose arguments name its own port (`--advertise-url`), so
    /// it cannot be told port 0: tries free ports until one is not taken
    /// by the time the server binds it.
    pub fn start_advertised(
        stores: &Stores,
        log_dir: &Path,
        extra: impl Fn(u16) -> Vec<String>,
    ) -> Server {
        Self::start_advertised_from(stores, log_dir, free_port, extra)
    }

    /// [`start_advertised`](Self::start_advertised), trying the ports
    /// `next_port` gives.
    pub fn start_advertised_from(
        stores: &Stores,
        log_dir: &Path,
        mut next_port: impl FnMut() -> u16,
        extra: impl Fn(u16) -> Vec<String>,
    ) -> Server {
        let mut last = String::new();
        for _ in 0..10 {
            let port = next_port();
            let args = extra(port);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            match Self::try_start_logged(port, stores, log_dir, &args, "warn") {
                Ok(s) => return s,
                Err(e) if e.contains(ADDR_IN_USE) => last = e,
                Err(e) => panic!("{e}"),
            }
        }
        panic!("no free port in 10 tries; the last:\n{last}")
    }

    /// [`start_logged`](Self::start_logged), with the reason a server did
    /// not come up (its log, which holds a bind error) as the error.
    pub fn try_start_logged(
        port: u16,
        stores: &Stores,
        log_dir: &Path,
        extra: &[&str],
        rust_log: &str,
    ) -> Result<Server, String> {
        static STARTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let pid = std::process::id();
        let named = |port: u16| log_dir.join(format!("server-{port}-{pid}.log"));
        // Appended, so a server restarted on its port keeps the log of the
        // one before it. One told to take any port is renamed once its
        // port is known.
        let log = if port == 0 {
            let n = STARTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            log_dir.join(format!("server-new{n}-{pid}.log"))
        } else {
            named(port)
        };
        let from = fs::metadata(&log).map_or(0, |m| m.len());
        let out = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        let err = out.try_clone().unwrap();
        let log_file = fs::File::open(&log).ok();
        let mut child = Command::new(bin("leep-server"))
            .args(["--listen", &format!("127.0.0.1:{port}")])
            .args(["--meta", &stores.meta, "--blobs", &stores.blobs])
            // A loaded machine must not drop the session update a test reads
            // right after a commit (the default bound is 250ms).
            .args(["--debug-session-create-bound", "10s"])
            .args(extra)
            .env("RUST_LOG", with_listening(rust_log))
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .spawn_locked()
            .expect("spawn leep-server");
        let addr = try_wait_listening(&mut child, &log, from, LISTENING)?;
        if port != 0 && addr.port() != port {
            let _ = child.kill();
            return Err(format!(
                "leep-server asked for port {port} listens on {addr}"
            ));
        }
        let metrics_addr = match extra.contains(&"--metrics-listen") {
            true => Some(try_wait_listening(
                &mut child,
                &log,
                from,
                METRICS_LISTENING,
            )?),
            false => None,
        };
        let log = if port == 0
            && !named(addr.port()).exists()
            && fs::rename(&log, named(addr.port())).is_ok()
        {
            named(addr.port())
        } else {
            log
        };
        let mut s = Server {
            child: Some(child),
            addr,
            url: format!("http://{addr}"),
            metrics_addr,
            log,
            log_file,
        };
        s.wait_healthy();
        Ok(s)
    }

    /// Ready once its own listener (read from its log) answers: whatever
    /// else answers on that address is never taken for it.
    fn wait_healthy(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                panic!(
                    "leep-server exited early ({status}); log:\n{}",
                    self.log_text()
                );
            }
            if health_ok(self.addr) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "leep-server not healthy within 30s; log:\n{}",
                self.log_text()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// The log file, appended to by every server started on this port.
    pub fn log_path(&self) -> &Path {
        &self.log
    }

    /// Send SIGHUP, which makes the server reload its config files.
    pub fn sighup(&self) {
        let pid = self.child.as_ref().expect("server not running").id();
        let status = Command::new("kill")
            .args(["-HUP", &pid.to_string()])
            .status_locked()
            .expect("run kill");
        assert!(status.success(), "kill -HUP {pid} failed");
    }

    /// The running server's process id (`None` once killed).
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// SIGKILL, so durability does not depend on a clean shutdown.
    pub fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Whether the server was still running when the test gave up: a
        // server that died says so, with its exit status or signal.
        let state = match self.child.as_mut().map(|c| c.try_wait()) {
            None => "killed by the test before".to_string(),
            Some(Ok(None)) => "still running; killed now".to_string(),
            Some(Ok(Some(status))) => format!("had exited: {}", exit_text(status)),
            Some(Err(e)) => format!("unknown ({e})"),
        };
        self.kill();
        // A failing test shows the server's side in CI, where the log file
        // is gone with the runner.
        // Not eprintln!: a failed write would panic, and a panic in a drop
        // during unwinding aborts the process.
        if std::thread::panicking() {
            let text = match self.log_file.as_mut() {
                Some(f) => read_from_start(f),
                None => fs::read(&self.log).map_err(|e| e.to_string()),
            };
            let _ = writeln!(
                std::io::stderr(),
                "leep-server on {} {state}\n{}",
                self.addr,
                tail_of(&self.log, text, LOG_TAIL_LINES)
            );
        }
    }
}

/// An exit status, with the signal that ended the process where there is
/// one.
fn exit_text(status: std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            let core = if status.core_dumped() {
                ", core dumped"
            } else {
                ""
            };
            return format!("killed by signal {sig}{core}");
        }
    }
    status.to_string()
}

/// All of `f`, read from its start (it may be deleted already).
fn read_from_start(f: &mut fs::File) -> Result<Vec<u8>, String> {
    use std::io::Seek;
    let mut buf = Vec::new();
    f.seek(std::io::SeekFrom::Start(0))
        .and_then(|_| f.read_to_end(&mut buf))
        .map(|_| buf)
        .map_err(|e| e.to_string())
}

/// The line a server logs once its listener is bound, and the one for its
/// metrics listener; both carry `addr=`.
pub const LISTENING: &str = "leep-server listening";
pub const METRICS_LISTENING: &str = "metrics listening on /metrics";

/// `rust_log` with the server's listening lines turned on, which the
/// helpers read the bound address from.
pub fn with_listening(rust_log: &str) -> String {
    format!("{rust_log},leep_server::listening=info")
}

/// What the OS says when an address is taken (Linux and macOS).
pub const ADDR_IN_USE: &str = "Address already in use";

/// The address in the first `what` line (see [`LISTENING`]) that `child`
/// wrote to the log at `path` past byte `from`; waits up to 30s. A child
/// that exits first (its address taken, say) fails the test with its log.
/// Needs a `leep-server` from this tree (or later): an older one logs the
/// line under `leep_server`, which a `warn` filter hides.
pub fn wait_listening(child: &mut Child, path: &Path, from: u64, what: &str) -> SocketAddr {
    try_wait_listening(child, path, from, what).unwrap_or_else(|e| panic!("{e}"))
}

/// [`wait_listening`], returning the failure with the log's tail; the
/// child is killed and reaped then.
pub fn try_wait_listening(
    child: &mut Child,
    path: &Path,
    from: u64,
    what: &str,
) -> Result<SocketAddr, String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        // Exit first, then read: a child that logged the line and exited
        // is still seen to have logged it.
        let exited = child.try_wait().ok().flatten();
        let new = read_after(path, from);
        let found = listening_addr(&new, what);
        if let Some(addr) = found {
            return Ok(addr);
        }
        if exited.is_some() || Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            let why = exited.map_or("did not log it within 30s".into(), |s| {
                format!("exited first: {}", exit_text(s))
            });
            return Err(format!(
                "no `{what}` line from leep-server: {why}\n{}",
                tail_of(path, Ok(new), LOG_TAIL_LINES)
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// What the log at `path` holds past byte `from`: this start's lines,
/// not those of every earlier start on the port.
fn read_after(path: &Path, from: u64) -> Vec<u8> {
    use std::io::Seek;
    let mut bytes = Vec::new();
    if let Ok(mut f) = fs::File::open(path) {
        if f.seek(std::io::SeekFrom::Start(from)).is_ok() {
            let _ = f.read_to_end(&mut bytes);
        }
    }
    bytes
}

/// The `addr=` of the first whole `what` line in `log`. A line whose line
/// break is not written yet is not taken: `addr=127.0.0.1:12` may be the
/// start of port 12345.
pub fn listening_addr(log: &[u8], what: &str) -> Option<SocketAddr> {
    let whole = &log[..log.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1)];
    String::from_utf8_lossy(whole)
        .lines()
        .filter(|l| l.contains(what))
        .find_map(|l| l.split_whitespace().find_map(|w| w.strip_prefix("addr=")))
        .and_then(|a| a.parse().ok())
}

/// Lines of a server's log a failing test prints.
pub const LOG_TAIL_LINES: usize = 60;

/// The last `n` lines of the log at `path`, under a line naming it.
pub fn log_tail(path: &Path, n: usize) -> String {
    tail_of(path, fs::read(path).map_err(|e| e.to_string()), n)
}

/// [`log_tail`] of the log at `path` already read as `bytes`.
fn tail_of(path: &Path, bytes: Result<Vec<u8>, String>, n: usize) -> String {
    let text = bytes
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_else(|e| format!("(cannot read it: {e})"));
    let lines: Vec<&str> = text.lines().collect();
    let tail = &lines[lines.len().saturating_sub(n)..];
    format!(
        "--- last {} of {} lines of {} ---\n{}",
        tail.len(),
        lines.len(),
        path.display(),
        tail.join("\n")
    )
}

fn health_ok(addr: SocketAddr) -> bool {
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let req = "GET /v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    if s.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut body = String::new();
    let _ = s.read_to_string(&mut body);
    body.starts_with("HTTP/1.1 200") && body.contains("ok")
}

/// POST a JSON body straight to the server, for requests the CLI never
/// makes. Returns the status code and the response body.
pub fn post_json(addr: SocketAddr, path: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).expect("connect");
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    let status = resp.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = resp
        .split("\r\n\r\n")
        .nth(1)
        .unwrap_or_default()
        .to_string();
    (status, body)
}

/// One HTTP request with a binary body, for clients that must see exactly
/// what the server answered (or that it did not). Returns the status and the
/// response body; any transport failure is an `Err`, as it is for a client
/// whose server was just killed.
/// What the server requires a body of `method` on `path` to declare.
fn content_type(method: &str, path: &str) -> &'static str {
    if method == "PUT" || path == "/v1/submit" {
        "application/octet-stream"
    } else {
        "application/json"
    }
}

pub fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: &[u8],
) -> std::io::Result<(u16, Vec<u8>)> {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    s.set_write_timeout(Some(Duration::from_secs(30)))?;
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: {}\r\nContent-Length: {}\r\n\r\n",
        content_type(method, path),
        body.len()
    );
    s.write_all(head.as_bytes())?;
    s.write_all(body)?;
    let mut resp = Vec::new();
    s.read_to_end(&mut resp)?;
    let bad = |what: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, what.to_string());
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| bad("truncated response"))?;
    let head = String::from_utf8_lossy(&resp[..split]).into_owned();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| bad("no status"))?;
    let body = resp[split + 4..].to_vec();
    let declared = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse::<usize>().ok())?
    });
    if declared.is_some_and(|n| n != body.len()) {
        return Err(bad("response cut short"));
    }
    Ok((status, body))
}

/// Send a request and hang up `after` later without reading the answer, as a
/// client does when it times out: the server may be anywhere in the request,
/// including just past its commit.
pub fn http_abandon(addr: SocketAddr, method: &str, path: &str, body: &[u8], after: Duration) {
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else {
        return;
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: {}\r\nContent-Length: {}\r\n\r\n",
        content_type(method, path),
        body.len()
    );
    if s.write_all(head.as_bytes()).is_ok() && s.write_all(body).is_ok() {
        std::thread::sleep(after);
    }
    let _ = s.shutdown(std::net::Shutdown::Both);
}

/// GET straight from the server, for requests the CLI would retry or never
/// make. Returns the status, the raw response head (lower-cased) and the body.
pub fn http_get(addr: SocketAddr, path: &str, token: Option<&str>) -> (u16, String, String) {
    let mut s = TcpStream::connect(addr).expect("connect");
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).unwrap();
    let split = resp.windows(4).position(|w| w == b"\r\n\r\n");
    let (head, body) = match split {
        Some(i) => (&resp[..i], &resp[i + 4..]),
        None => (&resp[..], &[][..]),
    };
    let head = String::from_utf8_lossy(head).to_lowercase();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = if head.contains("transfer-encoding: chunked") {
        dechunk(body)
    } else {
        body.to_vec()
    };
    (status, head, String::from_utf8(body).unwrap())
}

/// Long responses (a big log) stream with chunked encoding.
fn dechunk(mut rest: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let eol = rest
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("chunk size line");
        let line = std::str::from_utf8(&rest[..eol]).unwrap();
        let size = usize::from_str_radix(line.split(';').next().unwrap().trim(), 16).unwrap();
        rest = &rest[eol + 2..];
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

/// Settings for the `leep` client shared by every working copy of a test.
#[derive(Clone)]
pub struct Client {
    pub server: String,
    pub cache: PathBuf,
}

impl Client {
    pub fn new(server: &str, cache: &Path) -> Client {
        Client {
            server: server.to_string(),
            cache: cache.to_path_buf(),
        }
    }

    pub fn cmd(&self, cwd: &Path) -> Command {
        let mut c = Command::new(bin("leep"));
        c.current_dir(cwd)
            .env("LEEP_SERVER", &self.server)
            .env("LEEP_CACHE_DIR", &self.cache)
            .env("LEEP_AUTHOR", "e2e")
            .env_remove("LEEP_AGENT_MODEL")
            .env_remove("LEEP_AGENT_SESSION")
            .env_remove("LEEP_AGENT_PROMPT")
            .env_remove("LEEP_AGENT_TESTS")
            .env_remove("LEEP_LAND_REQUIRE_REF")
            .env_remove("LEEP_SIGNING_KEY")
            // Never the caller's credentials for another server: a test
            // that needs a token sets it after this.
            .env_remove("LEEP_TOKEN")
            .env_remove("LEEP_EXTRA_HEADERS");
        c
    }

    /// Run `leep` and return the raw output, whatever the exit code.
    pub fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.cmd(cwd)
            .args(args)
            .output_locked()
            .unwrap_or_else(|e| panic!("spawn leep {args:?}: {e}"))
    }

    /// Run `leep`, panicking with its output unless it exits 0.
    pub fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.run(cwd, args);
        assert_ok(&out, &format!("leep {args:?} in {}", cwd.display()));
        stdout(&out)
    }

    pub fn json(&self, cwd: &Path, args: &[&str]) -> serde_json::Value {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = self.ok(cwd, &full);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad json from {args:?}: {e}\n{out}"))
    }
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub fn assert_ok(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed ({})\n--- stdout\n{}\n--- stderr\n{}",
        out.status,
        stdout(out),
        stderr(out)
    );
}

/// Run `leep-server --meta M --blobs B <args>` (a subcommand such as `verify`)
/// against `stores` and return its output, whatever the exit code.
pub fn server_cmd(stores: &Stores, args: &[&str]) -> Output {
    Command::new(bin("leep-server"))
        .args(["--meta", &stores.meta, "--blobs", &stores.blobs])
        .args(args)
        .env("RUST_LOG", "warn")
        .output_locked()
        .expect("spawn leep-server")
}

/// Run `leep-git` with the given arguments, panicking unless it succeeds.
pub fn leep_git(args: &[&str]) -> String {
    let out = Command::new(bin("leep-git"))
        .args(args)
        .env("RUST_LOG", "warn")
        .output_locked()
        .expect("spawn leep-git");
    assert_ok(&out, &format!("leep-git {args:?}"));
    stdout(&out)
}

/// Run git with a deterministic identity and no user configuration.
pub fn git(dir: &Path, args: &[&str]) -> String {
    git_dated(dir, args, "2024-01-01T00:00:00+0000")
}

pub fn git_dated(dir: &Path, args: &[&str], date: &str) -> String {
    let mut c = Command::new("git");
    c.current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_COMMITTER_NAME", "Fixture Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date);
    let out = c
        .output_locked()
        .unwrap_or_else(|e| panic!("spawn git {args:?}: {e}"));
    assert_ok(&out, &format!("git {args:?}"));
    stdout(&out)
}

pub fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

/// Count regular files below `dir` (0 if it does not exist).
pub fn count_files(dir: &Path) -> usize {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .map(|e| {
            let p = e.path();
            if p.is_dir() {
                count_files(&p)
            } else {
                1
            }
        })
        .sum()
}

/// Count the objects in a CLI cache (`LEEP_CACHE_DIR`): every file except
/// the cache's own bookkeeping, the `.lock` file and the `worktrees/`
/// registry of working copies that `leep cache prune` reads.
pub fn count_cache_objects(cache: &Path) -> usize {
    let Ok(rd) = fs::read_dir(cache) else {
        return 0;
    };
    rd.flatten()
        .filter(|e| !matches!(e.file_name().to_str(), Some(".lock" | "worktrees")))
        .map(|e| {
            let p = e.path();
            if p.is_dir() {
                count_files(&p)
            } else {
                1
            }
        })
        .sum()
}

/// Loose garbage collection mark segments under a filesystem blob store
/// (ADR 0103): bookkeeping `gc` writes, not content.
pub fn mark_segment_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return out;
    };
    for shard in rd.flatten() {
        let name = shard.file_name().to_string_lossy().into_owned();
        if name.len() != 2 || !shard.path().is_dir() {
            continue;
        }
        for f in fs::read_dir(shard.path()).unwrap().flatten() {
            let rest = f.file_name().to_string_lossy().into_owned();
            let Ok(hash) = format!("{name}{rest}").parse::<leep_core::Hash>() else {
                continue;
            };
            let Ok(data) = fs::read(f.path()) else {
                continue;
            };
            if leep_derive::gc_segments::is_segment(&hash, &data) {
                out.push(f.path());
            }
        }
    }
    out
}

/// [`count_files`] without the mark segments.
pub fn count_objects(dir: &Path) -> usize {
    count_files(dir) - mark_segment_files(dir).len()
}

/// A throwaway `leep_e2e_*` database, dropped on `Drop`, a failing test's
/// included: `PgDb::create("leep_e2e")`, `None` (after printing a note)
/// when `LEEP_TEST_POSTGRES_URL` is unset.
#[allow(unused_imports)]
pub use leep_meta::pg_test::TestDb as PgDb;

/// Let the leases a SIGKILLed process (`pid`) left lapse now rather than
/// after their TTL (60 s for the gc lease and the derived-segments lease,
/// a wait the crash tests used to pay about forty times per run). The rows
/// are put in the state an expiry (or a release) leaves, so the next holder
/// takes them through the same path as after a real lapse. Only that dead
/// process's gc and maintenance leases are touched (holder names carry the
/// pid), never one a live server or gc holds. The lapse itself is covered
/// by the lease tests in leep-derive and leep-meta. With
/// `LEEP_CRASH_REAL_LEASE=1` this does nothing and the tests wait the TTLs
/// out, as the nightly soak can afford to. Returns the rows changed.
pub fn lapse_leases_of(stores: &Stores, pid: u32) -> u64 {
    use sqlx::Connection;
    if std::env::var_os("LEEP_CRASH_REAL_LEASE").is_some() {
        return 0;
    }
    let sql = format!(
        "UPDATE leases SET renewed_at = 0, expires_at = 0 \
         WHERE scope IN ('{}', 'maintenance') AND holder LIKE '%-{pid}-%'",
        leep_core::GC_LEASE_SCOPE
    );
    let meta = stores.meta.clone();
    // A thread of its own: callers may be inside a runtime already.
    std::thread::spawn(move || {
        let sql = sqlx::AssertSqlSafe(sql);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                if meta.starts_with("sqlite:") {
                    let mut c = sqlx::SqliteConnection::connect(&meta).await.unwrap();
                    sqlx::query(sql)
                        .execute(&mut c)
                        .await
                        .unwrap()
                        .rows_affected()
                } else {
                    let mut c = sqlx::PgConnection::connect(&meta).await.unwrap();
                    sqlx::query(sql)
                        .execute(&mut c)
                        .await
                        .unwrap()
                        .rows_affected()
                }
            })
    })
    .join()
    .unwrap()
}

impl Server {
    /// SIGKILL the server, then let the leases it held lapse at once
    /// ([`lapse_leases_of`]), so the next server on these stores need not
    /// wait out their TTL.
    pub fn kill_and_lapse(mut self, stores: &Stores) {
        if let Some(pid) = self.pid() {
            self.kill();
            lapse_leases_of(stores, pid);
        }
    }
}

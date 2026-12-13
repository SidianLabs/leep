//! The version handshake note and `leep upgrade`, with the real binary
//! against small mock servers (ADR 0120).

use std::collections::HashMap;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;

use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use leep_cli::release::{exe_name, sha256_hex, targets};

/// A served file: its headers and body.
type Served = (Vec<(&'static str, String)>, Vec<u8>);
type Files = Arc<HashMap<String, Served>>;

/// Serves `files` by path, each with its own headers; 404 otherwise.
fn serve(files: HashMap<String, Served>) -> String {
    async fn get(State(files): State<Files>, uri: Uri) -> Response {
        match files.get(uri.path()) {
            Some((headers, body)) => {
                let mut r = body.clone().into_response();
                for (k, v) in headers {
                    r.headers_mut().insert(*k, v.parse().unwrap());
                }
                r
            }
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }
    let app = Router::new().fallback(get).with_state(Arc::new(files));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let l = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(l, app).await.unwrap();
            });
    });
    format!("http://{addr}")
}

fn leep(home: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    c.args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("LOCALAPPDATA", home.join("local"))
        .env_remove("LEEP_SERVER")
        .env_remove("LEEP_TOKEN")
        .env_remove("LEEP_RELEASES_URL")
        .env_remove("LEEP_NO_VERSION_CHECK")
        .env_remove("LEEP_EXTRA_HEADERS");
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

const WHOAMI: &str =
    r#"{"name":"me","role":"write","kind":"person","lineage":["me"],"expires":null}"#;

fn whoami_server(version: &str, features: &str) -> String {
    let headers = vec![
        ("content-type", "application/json".to_string()),
        ("leep-version", version.to_string()),
        ("leep-features", features.to_string()),
    ];
    serve(HashMap::from([(
        "/v1/whoami".to_string(),
        (headers, WHOAMI.as_bytes().to_vec()),
    )]))
}

#[test]
fn older_client_is_told_once_a_day() {
    let home = tempfile::tempdir().unwrap();
    let newer = whoami_server("99.0.0", "land-id,blob-batch");
    let run = |server: &str, env: &[(&str, &str)]| {
        let o = leep(home.path(), env, &["--server", server, "whoami"]);
        assert!(o.status.success(), "{}", stderr(&o));
        stderr(&o)
    };
    let first = run(&newer, &[]);
    assert!(
        first.contains("is older than its server (the server runs 99.0.0)"),
        "{first}"
    );
    assert!(first.contains("leep upgrade"), "{first}");
    assert_eq!(first.matches("older than its server").count(), 1, "{first}");
    let second = run(&newer, &[]);
    assert!(!second.contains("older than its server"), "{second}");

    // New skew (a feature this build never heard of) is news the same day.
    let more = whoami_server("99.0.0", "land-id,teleport");
    let third = run(&more, &[]);
    assert!(third.contains("lacks: teleport"), "{third}");

    // Silenced on request; same build: never a word.
    let other = tempfile::tempdir().unwrap();
    let o = leep(
        other.path(),
        &[("LEEP_NO_VERSION_CHECK", "1")],
        &["--server", &newer, "whoami"],
    );
    assert!(!stderr(&o).contains("older than its server"));
    let same = whoami_server(
        env!("CARGO_PKG_VERSION"),
        &leep_core::version::features_header(),
    );
    let o = leep(other.path(), &[], &["--server", &same, "whoami"]);
    assert!(
        !stderr(&o).contains("older than its server"),
        "{}",
        stderr(&o)
    );
}

fn tar_gz(files: &[(String, &[u8])]) -> Vec<u8> {
    let mut b = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for (name, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o755);
        h.set_cksum();
        b.append_data(&mut h, name, *data).unwrap();
    }
    b.into_inner().unwrap().finish().unwrap()
}

/// Stand-ins for the released binaries: scripts that answer `--version`.
const NEW_LEEP: &[u8] = b"#!/bin/sh\necho leep 99.0.0\n";
const NEW_MCP: &[u8] = b"#!/bin/sh\necho leep-mcp 99.0.0\n";
/// One that cannot run here (as a build for a newer C library could not).
const BROKEN: &[u8] = b"#!/bin/sh\necho 'GLIBC_9.99 not found' >&2; exit 127\n";

/// A release site for this machine's target, with `sha` as the archive's
/// claimed checksum (`None`: the right one) and `leep` as its leep.
fn release_site(sha: Option<&str>, leep: &[u8]) -> String {
    let target = targets()[0];
    let dir = format!("leep-99.0.0-{target}");
    let archive = tar_gz(&[
        (format!("{dir}/{}", exe_name("leep")), leep),
        (format!("{dir}/{}", exe_name("leep-mcp")), NEW_MCP),
        (format!("{dir}/LICENSE"), b"license".as_slice()),
    ]);
    let manifest = serde_json::json!({
        "schema": 1,
        "version": "99.0.0",
        "source": "f00d",
        "targets": {
            target: {
                "url": format!("99.0.0/{dir}.tar.gz"),
                "sha256": sha.map_or_else(|| sha256_hex(&archive), str::to_string),
                "size": archive.len(),
            }
        }
    });
    serve(HashMap::from([
        (
            "/rel/manifest.json".to_string(),
            (vec![], serde_json::to_vec(&manifest).unwrap()),
        ),
        (format!("/rel/99.0.0/{dir}.tar.gz"), (vec![], archive)),
    ]))
}

#[cfg(unix)]
#[test]
fn upgrade_installs_both_binaries_from_the_manifest() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join(exe_name("leep")), b"old").unwrap();
    let site = format!("{}/rel", release_site(None, NEW_LEEP));

    let o = leep(
        home.path(),
        &[],
        &["--json", "upgrade", "--check", "--from", &site],
    );
    assert!(o.status.success(), "{}", stderr(&o));
    let report: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(report["latest"], "99.0.0");
    assert_eq!(report["update_available"], true);
    assert_eq!(std::fs::read(bin.join(exe_name("leep"))).unwrap(), b"old");

    let dir = bin.to_str().unwrap();
    let o = leep(
        home.path(),
        &[("LEEP_RELEASES_URL", &site)],
        &["upgrade", "--dir", dir],
    );
    assert!(o.status.success(), "{}", stderr(&o));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("-> 99.0.0 (source f00d)"), "{out}");
    assert_eq!(std::fs::read(bin.join(exe_name("leep"))).unwrap(), NEW_LEEP);
    assert_eq!(
        std::fs::read(bin.join(exe_name("leep-mcp"))).unwrap(),
        NEW_MCP
    );
    let names = std::fs::read_dir(&bin).unwrap().count();
    assert_eq!(names, 2, "no temporaries or .old files left");
}

#[cfg(unix)]
#[test]
fn upgrade_installs_nothing_that_does_not_run_here() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("leep"), b"old").unwrap();
    let site = format!("{}/rel", release_site(None, BROKEN));
    let o = leep(
        home.path(),
        &[],
        &["upgrade", "--from", &site, "--dir", bin.to_str().unwrap()],
    );
    assert!(!o.status.success());
    let err = stderr(&o);
    assert!(err.contains("does not run on this machine"), "{err}");
    assert!(err.contains("GLIBC_9.99"), "{err}");
    assert_eq!(std::fs::read(bin.join("leep")).unwrap(), b"old");
    assert_eq!(std::fs::read_dir(&bin).unwrap().count(), 1);
}

#[test]
fn upgrade_refuses_a_checksum_mismatch() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join(exe_name("leep")), b"old").unwrap();
    let site = format!("{}/rel", release_site(Some(&"0".repeat(64)), NEW_LEEP));
    let o = leep(
        home.path(),
        &[],
        &["upgrade", "--from", &site, "--dir", bin.to_str().unwrap()],
    );
    assert!(!o.status.success());
    let err = stderr(&o);
    assert!(err.contains("checksum mismatch"), "{err}");
    assert!(err.contains("nothing was installed"), "{err}");
    assert_eq!(std::fs::read(bin.join(exe_name("leep"))).unwrap(), b"old");
    assert!(!bin.join(exe_name("leep-mcp")).exists());

    let o = leep(
        home.path(),
        &[],
        &["upgrade", "--from", "http://127.0.0.1:9/none"],
    );
    assert!(!o.status.success());
    assert!(stderr(&o).contains("cannot download"), "{}", stderr(&o));
}

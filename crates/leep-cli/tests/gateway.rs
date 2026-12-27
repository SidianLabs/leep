//! A gateway in front of the server, as hosted servers have: while the
//! server is stopped it answers 502, 503 or 530 with its own HTML page, it
//! can lose the answer of a land the server carried out, and it may answer
//! with a login page. The CLI says in one line that the answer did not come
//! from Leep, keeps its exit codes and `--json` codes, and lands a land
//! whose answer was lost only once when it is run again.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::{Gateway, GatewayPage, Mock};
use leep_core::{ChangesetId, FileKind};

/// Runs `leep` in `dir` with a private cache and none of the caller's
/// `LEEP_*` settings.
struct Leep {
    cache: tempfile::TempDir,
}

impl Leep {
    fn new() -> Leep {
        Leep {
            cache: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(dir)
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// A server like a real one (features in its headers), with or without
/// land ids, a file on `main`, and a working copy with one commit.
fn setup(leep: &Leep, land_ids: bool) -> (Mock, tempfile::TempDir) {
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        d.feature_headers = true;
        d.land_ids = land_ids;
    }
    mock.seed(None, &[("a.txt", "base\n", FileKind::Regular)], &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    std::fs::write(wc.path().join("b.txt"), "mine\n").unwrap();
    leep.ok(wc.path(), &["commit", "-m", "mine"]);
    (mock, wc)
}

fn set_gateway(mock: &Mock, g: Option<Gateway>) {
    mock.data.lock().unwrap().gateway = g;
}

fn main_head(mock: &Mock) -> ChangesetId {
    mock.data.lock().unwrap().refs["main"]
}

/// The `error` object of a `--json` failure.
fn json_error(out: &Output) -> serde_json::Value {
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)
        .or_else(|_| serde_json::from_slice(&out.stderr))
        .unwrap_or_else(|e| panic!("not JSON ({e}): {}", text(&out.stdout)));
    v["error"].clone()
}

/// No page markup, no `<unknown status code>`, and the status named once.
fn assert_one_line_from_gateway(what: &str, stderr: &str, status: &str) {
    assert!(
        !stderr.contains('<'),
        "{what}: the page was printed: {stderr}"
    );
    assert!(!stderr.contains("unknown status code"), "{what}: {stderr}");
    let said =
        format!("leep: HTTP {status} from something in front of the Leep server, not from Leep");
    assert_eq!(
        stderr
            .lines()
            .filter(|l| l.contains("HTTP "))
            .collect::<Vec<_>>(),
        vec![said.as_str()],
        "{what}: {stderr}"
    );
}

const COMMANDS: [&[&str]; 4] = [
    &["land", "--ref", "main"],
    &["sync"],
    &["commit", "-m", "more"],
    &["log", "-n", "1", "main"],
];

#[test]
fn a_gateway_page_is_one_line_that_says_it_is_not_from_leep() {
    let leep = Leep::new();
    for (code, status) in [
        (502, "502 Bad Gateway"),
        (503, "503 Service Unavailable"),
        (530, "530"),
    ] {
        let (mock, wc) = setup(&leep, true);
        std::fs::write(wc.path().join("c.txt"), "uncommitted\n").unwrap();
        let head = main_head(&mock);
        set_gateway(&mock, Some(Gateway::Page(GatewayPage::html(code))));
        for args in COMMANDS {
            let what = format!("{code} {args:?}");
            let out = leep.run(wc.path(), args);
            let stderr = text(&out.stderr);
            assert_eq!(out.status.code(), Some(3), "{what}: {stderr}");
            assert_one_line_from_gateway(&what, &stderr, status);
            assert!(
                stderr.contains("may be stopped or restarting"),
                "{what}: {stderr}"
            );
            assert!(!stderr.contains("request id below"), "{what}: {stderr}");

            let mut json = vec!["--json"];
            json.extend_from_slice(args);
            let out = leep.run(wc.path(), &json);
            assert_eq!(out.status.code(), Some(3), "{what} --json");
            let e = json_error(&out);
            assert_eq!(e["code"], "server", "{what}: {e}");
            assert_eq!(e["retryable"], true, "{what}: {e}");
            assert!(
                !e["message"].as_str().unwrap_or_default().contains('<'),
                "{what}: {e}"
            );
        }
        // Nothing was claimed or done: the commit was not made, main did
        // not move, and the change is still there to commit.
        assert_eq!(main_head(&mock), head);
        set_gateway(&mock, None);
        let status = leep.ok(wc.path(), &["status"]);
        assert!(status.contains("c.txt"), "{status}");
    }
}

#[test]
fn a_login_page_keeps_its_meaning() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, true);
    std::fs::write(wc.path().join("c.txt"), "uncommitted\n").unwrap();
    let head = main_head(&mock);
    set_gateway(&mock, Some(Gateway::Page(GatewayPage::login())));
    for args in COMMANDS {
        let out = leep.run(wc.path(), args);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{args:?}: {stderr}");
        assert!(!stderr.contains('<'), "{args:?}: {stderr}");
    }
    assert_eq!(main_head(&mock), head);
}

/// The land is carried out, its answer is lost, and the server stops. Run
/// again from the same working copy once it is back, it lands once.
#[test]
fn a_land_whose_answer_was_lost_lands_once_when_run_again() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, true);
    let before = main_head(&mock);
    set_gateway(&mock, Some(Gateway::CutLand(GatewayPage::html(502))));
    let out = leep.run(wc.path(), &["land", "--ref", "main"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert_one_line_from_gateway("cut land", &stderr, "502 Bad Gateway");
    assert!(stderr.contains("may have been carried out"), "{stderr}");
    assert!(stderr.contains("does not land twice"), "{stderr}");
    assert!(stderr.contains("From another working copy"), "{stderr}");
    let landed = main_head(&mock);
    assert_ne!(landed, before, "the server carried the land out");

    // Still stopped, now with a 503: not mistaken for a server without
    // land ids, and the kept id is not dropped.
    set_gateway(&mock, Some(Gateway::Page(GatewayPage::html(503))));
    for json in [false, true] {
        let args: &[&str] = if json {
            &["--json", "land", "--ref", "main"]
        } else {
            &["land", "--ref", "main"]
        };
        let out = leep.run(wc.path(), args);
        let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
        assert_eq!(out.status.code(), Some(3), "{args:?}: {all}");
        assert!(!all.contains("does not record land ids"), "{args:?}: {all}");
    }

    set_gateway(&mock, None);
    let out = leep.ok(wc.path(), &["--json", "land", "--ref", "main"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["landed"], landed.to_string(), "{out}");
    assert_eq!(main_head(&mock), landed, "landed once");
}

/// A land id kept from a land whose answer was lost goes only on
/// leep-server's own answer: a gateway refusing the next run's land with
/// its 403 page says nothing of the first, so the run after it sends the
/// same id, and the land is carried out once.
#[test]
fn a_gateways_refusal_keeps_the_id_of_a_lost_land() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, true);
    set_gateway(&mock, Some(Gateway::CutLand(GatewayPage::html(502))));
    let out = leep.run(wc.path(), &["land", "--ref", "main"]);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    let landed = main_head(&mock);

    // `/v1/ready` answers as the server does; only the land is refused.
    set_gateway(&mock, Some(Gateway::LandPage(GatewayPage::html(403))));
    let out = leep.run(wc.path(), &["land", "--ref", "main"]);
    let stderr = text(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("does not record land ids"), "{stderr}");
    assert!(!stderr.contains('<'), "{stderr}");

    set_gateway(&mock, None);
    let out = leep.ok(wc.path(), &["--json", "land", "--ref", "main"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["landed"], landed.to_string(), "{out}");
    assert_eq!(main_head(&mock), landed, "landed once");
    assert_eq!(
        mock.data.lock().unwrap().land_answers.len(),
        1,
        "every land went under the first id"
    );
}

/// A gateway's login page at `GET /v1/ready` is not a server too old to
/// record land ids.
#[test]
fn a_login_page_at_ready_is_not_an_old_server() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, true);
    set_gateway(&mock, Some(Gateway::CutLand(GatewayPage::html(530))));
    let out = leep.run(wc.path(), &["land", "--ref", "main"]);
    assert_eq!(out.status.code(), Some(3));
    let landed = main_head(&mock);

    set_gateway(&mock, Some(Gateway::Page(GatewayPage::login())));
    let out = leep.run(wc.path(), &["land", "--ref", "main"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("GET /v1/ready"), "{stderr}");
    assert!(stderr.contains("LEEP_EXTRA_HEADERS"), "{stderr}");
    assert!(!stderr.contains("does not record land ids"), "{stderr}");
    assert!(!stderr.contains('<'), "{stderr}");

    set_gateway(&mock, None);
    let out = leep.ok(wc.path(), &["--json", "land", "--ref", "main"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["landed"], landed.to_string(), "{out}");
    assert_eq!(main_head(&mock), landed);
}

/// Without land ids the run after the restart stops instead of sending, as
/// the message said it would.
#[test]
fn a_lost_land_on_a_server_without_land_ids_is_not_sent_again() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, false);
    set_gateway(&mock, Some(Gateway::CutLand(GatewayPage::html(502))));
    let out = leep.run(wc.path(), &["land", "--ref", "main"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("may have been carried out"), "{stderr}");
    assert!(stderr.contains("makes it stop instead"), "{stderr}");
    let landed = main_head(&mock);

    set_gateway(&mock, None);
    let out = leep.run(wc.path(), &["land", "--ref", "main"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("does not record land ids"), "{stderr}");
    assert_eq!(main_head(&mock), landed, "not sent again");
}

/// The id is kept in the working copy that sent the land: another working
/// copy has none, so its land of the same commit is a new land. Here the
/// commit is already on `main`, which that land says.
#[test]
fn another_working_copy_does_not_have_the_land_id() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, true);
    let commit = leep
        .ok(wc.path(), &["--json", "log", "-n", "1", "@"])
        .parse::<serde_json::Value>()
        .unwrap()["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    set_gateway(&mock, Some(Gateway::CutLand(GatewayPage::html(502))));
    assert_eq!(
        leep.run(wc.path(), &["land", "--ref", "main"])
            .status
            .code(),
        Some(3)
    );
    set_gateway(&mock, None);
    let other = tempfile::tempdir().unwrap();
    leep.ok(other.path(), &["--server", &mock.url, "init", "."]);
    let state = std::fs::read_to_string(other.path().join(".leep/state.json")).unwrap();
    assert!(!state.contains("pending_land"), "{state}");
    let state = std::fs::read_to_string(wc.path().join(".leep/state.json")).unwrap();
    assert!(
        state.contains("pending_land") && state.contains(&commit),
        "{state}"
    );
}

/// A gateway's own JSON, at 502, 503 and 200, is not Leep's error and not a
/// ready document: one line from in front of the server, and at
/// `/v1/ready` never a server without land ids.
#[test]
fn a_gateways_json_is_not_leeps() {
    let leep = Leep::new();
    for (code, body) in [
        (
            502,
            r#"{"error":"upstream connect error or disconnect/reset before headers"}"#,
        ),
        (503, r#"{"message":"Service Unavailable"}"#),
        (200, r#"{"message":"Sign in to continue"}"#),
    ] {
        let (mock, wc) = setup(&leep, true);
        std::fs::write(wc.path().join("c.txt"), "uncommitted\n").unwrap();
        let head = main_head(&mock);
        set_gateway(&mock, Some(Gateway::Page(GatewayPage::json(code, body))));
        for args in COMMANDS {
            let what = format!("{code} {args:?}");
            let out = leep.run(wc.path(), args);
            let stderr = text(&out.stderr);
            assert_eq!(out.status.code(), Some(3), "{what}: {stderr}");
            if code != 200 {
                assert!(
                    stderr.contains("from something in front of the Leep server"),
                    "{what}: {stderr}"
                );
                assert!(!stderr.contains("request id below"), "{what}: {stderr}");
            }
        }
        assert_eq!(main_head(&mock), head);

        // A land whose answer was lost, run again while the gateway answers
        // with its JSON: the kept id stays, and it lands once afterwards.
        set_gateway(&mock, None);
        leep.ok(wc.path(), &["commit", "-m", "c"]);
        set_gateway(&mock, Some(Gateway::CutLand(GatewayPage::html(502))));
        assert_eq!(
            leep.run(wc.path(), &["land", "--ref", "main"])
                .status
                .code(),
            Some(3)
        );
        let landed = main_head(&mock);
        set_gateway(&mock, Some(Gateway::Page(GatewayPage::json(code, body))));
        let out = leep.run(wc.path(), &["land", "--ref", "main"]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{code}: {stderr}");
        assert!(
            !stderr.contains("does not record land ids"),
            "{code}: {stderr}"
        );
        set_gateway(&mock, None);
        let out = leep.ok(wc.path(), &["--json", "land", "--ref", "main"]);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["landed"], landed.to_string(), "{code}: {out}");
        assert_eq!(main_head(&mock), landed, "{code}: landed once");
    }
}

/// A proxy that echoes the request id does not make its page Leep's, and
/// the hint does not ask for an id no server log has.
#[test]
fn an_echoed_request_id_does_not_make_a_page_leeps() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, true);
    std::fs::write(wc.path().join("c.txt"), "uncommitted\n").unwrap();
    set_gateway(&mock, Some(Gateway::Page(GatewayPage::html(502).echoing())));
    for args in COMMANDS {
        let out = leep.run(wc.path(), args);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{args:?}: {stderr}");
        assert_one_line_from_gateway(&format!("{args:?}"), &stderr, "502 Bad Gateway");
        assert!(!stderr.contains("request id below"), "{args:?}: {stderr}");
        // No land was sent: the gateway answered the land's first read.
        assert!(
            stderr.contains("may be stopped or restarting"),
            "{args:?}: {stderr}"
        );
    }
}

/// A proxy that does not pass `GET /v1/ready` on: the features come from
/// the headers of other answers, so sync replays local commits and a land
/// run again after a lost answer is sent again under its id.
#[test]
fn a_proxy_that_does_not_route_ready_stops_nothing() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, true);
    // main moves on, so sync replays the local commit (asking which
    // commits already landed).
    let head = main_head(&mock);
    mock.seed(
        Some(head),
        &[("other.txt", "theirs\n", FileKind::Regular)],
        &[],
    );
    set_gateway(&mock, Some(Gateway::ReadyNotRouted(GatewayPage::html(404))));
    let out = leep.run(wc.path(), &["sync"]);
    assert!(out.status.success(), "sync: {}", text(&out.stderr));

    set_gateway(&mock, Some(Gateway::CutLand(GatewayPage::html(502))));
    assert_eq!(
        leep.run(wc.path(), &["land", "--ref", "main"])
            .status
            .code(),
        Some(3)
    );
    let landed = main_head(&mock);
    set_gateway(&mock, Some(Gateway::ReadyNotRouted(GatewayPage::html(404))));
    let out = leep.run(wc.path(), &["--json", "land", "--ref", "main"]);
    assert!(out.status.success(), "land: {}", text(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["landed"], landed.to_string());
    assert_eq!(main_head(&mock), landed, "landed once");
}

/// Every connection refused: nothing was sent, so the land does not say it
/// may have been carried out, and the hint to check the URL stands.
#[test]
fn a_land_never_sent_says_so() {
    let leep = Leep::new();
    let (_mock, wc) = setup(&leep, true);
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let config = wc.path().join(".leep/config.json");
    let mut c: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    c["server"] = serde_json::json!(closed);
    std::fs::write(&config, serde_json::to_string(&c).unwrap()).unwrap();
    let out = leep.run(wc.path(), &["land", "--ref", "main"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("cannot reach"), "{stderr}");
    assert!(!stderr.contains("may have been carried out"), "{stderr}");
    assert!(stderr.contains("check the URL"), "{stderr}");
}

/// The land is carried out and its answer cut after half of its body: the
/// outcome is unknown, so the id is kept (the error stays as it was:
/// exit 3, not retryable), and the land run again lands once.
#[test]
fn a_land_answer_cut_inside_its_body_keeps_the_id() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, true);
    let before = main_head(&mock);
    set_gateway(&mock, Some(Gateway::CutLandBody));
    let out = leep.run(wc.path(), &["--json", "land", "--ref", "main"]);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    let e = json_error(&out);
    assert_eq!(e["retryable"], false, "{e}");
    assert!(
        e["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("may have been carried out"),
        "{e}"
    );
    let landed = main_head(&mock);
    assert_ne!(landed, before, "the server carried the land out");
    let state = std::fs::read_to_string(wc.path().join(".leep/state.json")).unwrap();
    assert!(state.contains("pending_land"), "{state}");

    let out = leep.ok(wc.path(), &["--json", "land", "--ref", "main"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["landed"], landed.to_string(), "{out}");
    assert_eq!(main_head(&mock), landed, "landed once");
}

/// Whether this working copy keeps a land id for a land without an answer.
fn keeps_land_id(wc: &Path) -> bool {
    let state = std::fs::read_to_string(wc.join(".leep/state.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&state).unwrap();
    !v["pending_land"].is_null()
}

/// A gateway's JSON that echoes the request id, as some do: it reads as
/// leep-server's in messages, but only a `Leep-` header says the request
/// reached the server.
fn echoing_login() -> GatewayPage {
    GatewayPage::json(403, r#"{"error":"sign in to continue"}"#).echoing()
}

/// One run: the land is carried out but its answer lost (a 504), and the
/// resend gets a gateway's echoing 403. The id stays, and the next run
/// lands once.
#[test]
fn an_echoing_gateway_after_a_lost_attempt_keeps_the_id() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, true);
    set_gateway(
        &mock,
        Some(Gateway::LandThen(GatewayPage::html(504), echoing_login())),
    );
    let out = leep.run(wc.path(), &["land", "--ref", "main"]);
    let stderr = text(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("may have been carried out"), "{stderr}");
    assert!(keeps_land_id(wc.path()), "{stderr}");
    let landed = main_head(&mock);

    set_gateway(&mock, None);
    let out = leep.ok(wc.path(), &["--json", "land", "--ref", "main"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["landed"], landed.to_string(), "{out}");
    assert_eq!(main_head(&mock), landed, "landed once");
    assert_eq!(mock.data.lock().unwrap().land_answers.len(), 1);
}

/// An id kept from an earlier run stays when a gateway's echoing JSON
/// refuses this run, and the run says why and what settles it.
#[test]
fn an_echoing_gateway_keeps_an_earlier_runs_id_and_says_so() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, true);
    set_gateway(&mock, Some(Gateway::CutLand(GatewayPage::html(502))));
    assert_eq!(
        leep.run(wc.path(), &["land", "--ref", "main"])
            .status
            .code(),
        Some(3)
    );
    let landed = main_head(&mock);

    set_gateway(&mock, Some(Gateway::LandPage(echoing_login())));
    let out = leep.run(wc.path(), &["land", "--ref", "main"]);
    let stderr = text(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("An earlier `leep land`"), "{stderr}");
    assert!(stderr.contains("its land id is kept"), "{stderr}");
    assert!(stderr.contains("lands once"), "{stderr}");
    assert!(keeps_land_id(wc.path()));

    set_gateway(&mock, None);
    let out = leep.ok(wc.path(), &["--json", "land", "--ref", "main"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["landed"], landed.to_string(), "{out}");
    assert_eq!(main_head(&mock), landed, "landed once");
    assert_eq!(mock.data.lock().unwrap().land_answers.len(), 1);
}

/// A server without `Leep-` headers that refuses a land for good keeps a
/// kept id, which costs nothing: it refuses each run the same way, and once
/// the cause is gone the same id lands, once.
#[test]
fn an_older_servers_refusal_of_a_kept_land_does_not_stick() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, true);
    // Kept, not carried out: a gateway's 502 for the land alone.
    set_gateway(&mock, Some(Gateway::LandPage(GatewayPage::html(502))));
    assert_eq!(
        leep.run(wc.path(), &["land", "--ref", "main"])
            .status
            .code(),
        Some(3)
    );
    assert!(keeps_land_id(wc.path()));
    let before = main_head(&mock);

    set_gateway(&mock, None);
    {
        let mut d = mock.data.lock().unwrap();
        d.feature_headers = false;
        d.require_review.insert("main".into());
    }
    for _ in 0..2 {
        let out = leep.run(wc.path(), &["land", "--ref", "main"]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(!stderr.contains("does not record land ids"), "{stderr}");
        assert_eq!(main_head(&mock), before);
    }

    mock.data.lock().unwrap().require_review.clear();
    leep.ok(wc.path(), &["land", "--ref", "main"]);
    assert_ne!(main_head(&mock), before, "landed");
    assert_eq!(mock.data.lock().unwrap().land_answers.len(), 1);
    assert!(!keeps_land_id(wc.path()));
}

/// Any answer of a gateway can come after it passed the land on, so each
/// keeps a new id and says so, and still says what the gateway answered.
#[test]
fn a_new_id_is_kept_on_any_answer_of_a_gateway() {
    for status in [401, 403, 404, 405, 408, 413, 504, 524] {
        let leep = Leep::new();
        let (mock, wc) = setup(&leep, true);
        set_gateway(&mock, Some(Gateway::LandPage(GatewayPage::html(status))));
        let out = leep.run(wc.path(), &["land", "--ref", "main"]);
        let stderr = text(&out.stderr);
        assert_ne!(out.status.code(), Some(0), "{status}");
        assert!(keeps_land_id(wc.path()), "{status}: {stderr}");
        assert!(stderr.contains("may have been carried out"), "{stderr}");
        assert!(stderr.contains(&status.to_string()), "{status}: {stderr}");
        assert!(
            stderr.contains("something in front of"),
            "{status}: {stderr}"
        );
    }
}

/// The land is carried out and the gateway answers it with a 404, as when
/// the page for its own error is missing. Run again, it lands once.
#[test]
fn a_gateways_404_after_the_land_lands_once_when_run_again() {
    let leep = Leep::new();
    let (mock, wc) = setup(&leep, true);
    let page = |status| GatewayPage::html(status);
    set_gateway(&mock, Some(Gateway::LandThen(page(404), page(404))));
    let out = leep.run(wc.path(), &["land", "--ref", "main"]);
    let stderr = text(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("may have been carried out"), "{stderr}");
    let landed = main_head(&mock);

    set_gateway(&mock, None);
    let out = leep.ok(wc.path(), &["--json", "land", "--ref", "main"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["landed"], landed.to_string(), "{out}");
    assert_eq!(main_head(&mock), landed, "landed once");
    assert_eq!(mock.data.lock().unwrap().land_answers.len(), 1);
}

/// The hint of a run whose error keeps an earlier run's id is the error's
/// own hint, ended as a sentence, then the sentence about the kept id: for
/// a gateway's 401 and 403, and for a refused connection.
#[test]
fn a_kept_ids_hint_follows_the_errors_own_as_a_sentence() {
    let ends_a_sentence = |hint: &str| {
        let i = hint.find(" An earlier `leep land`").expect(hint);
        let before = hint[..i].trim_end_matches(['"', '\'', '`', ')', ']']);
        assert!(before.ends_with(['.', '?', '!']), "{hint}");
        assert!(!hint.contains(".."), "{hint}");
        assert!(!hint.contains("?."), "{hint}");
    };
    for status in [401, 403, 0] {
        let leep = Leep::new();
        let (mock, wc) = setup(&leep, true);
        set_gateway(&mock, Some(Gateway::CutLand(GatewayPage::html(502))));
        assert_eq!(
            leep.run(wc.path(), &["land", "--ref", "main"])
                .status
                .code(),
            Some(3)
        );
        let config = wc.path().join(".leep/config.json");
        let saved = std::fs::read_to_string(&config).unwrap();
        if status == 0 {
            // A closed port: the connection is refused.
            let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", closed.local_addr().unwrap());
            drop(closed);
            let mut v: serde_json::Value = serde_json::from_str(&saved).unwrap();
            v["server"] = url.into();
            std::fs::write(&config, v.to_string()).unwrap();
        } else {
            set_gateway(&mock, Some(Gateway::LandPage(GatewayPage::html(status))));
        }
        let out = leep.run(wc.path(), &["--json", "land", "--ref", "main"]);
        let v: serde_json::Value = serde_json::from_str(&text(&out.stdout))
            .unwrap_or_else(|_| serde_json::from_str(&text(&out.stderr)).unwrap());
        let hint = v["error"]["hint"].as_str().unwrap_or_default().to_string();
        eprintln!("{status}: {hint}");
        ends_a_sentence(&hint);
        assert!(keeps_land_id(wc.path()), "{status}");
        std::fs::write(&config, saved).unwrap();
    }
}

#![cfg(feature = "server")]
//! The claudectl client against the real server code and a synthetic Anthropic API.
use assert_cmd::Command;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use claudectl::server::{app, engine::Endpoints};
use serde_json::json;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

const AMIR: &str = "amir@sawmills.ai";

struct Running {
    origin: String,
    api: String,
    seed_expires_at: i64,
    refreshes: Arc<AtomicUsize>,
    server: Arc<app::Server>,
    runtime: tokio::runtime::Runtime,
}
impl Running {
    fn register(&self, name: &str) -> (String, String) {
        self.runtime
            .block_on(app::register(self.server.store(), AMIR, name))
            .unwrap()
    }
}

fn start(state: &Path, key: &Path) -> Running {
    start_with_lifetime(state, key, 3600)
}

fn start_with_lifetime(state: &Path, key: &Path, lifetime: i64) -> Running {
    start_for_users(state, key, lifetime, vec![AMIR.into()])
}

fn start_for_users(state: &Path, key: &Path, lifetime: i64, allowed_users: Vec<String>) -> Running {
    let seed_expires_at = chrono::Utc::now().timestamp_millis() + lifetime * 1_000;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let refreshes = Arc::new(AtomicUsize::new(0));
    let counter = refreshes.clone();
    let inference_counter = refreshes.clone();
    let grants = Arc::new(Mutex::new(HashMap::from([(
        "synthetic-seed".to_string(),
        seed_expires_at,
    )])));
    let token_grants = grants.clone();
    let (origin, server, api) = runtime.block_on(async {
        let provider = Router::new()
            .route(
                "/api/oauth/profile",
                get(|headers: HeaderMap| async move {
                    let user = if headers.get("authorization").is_some_and(|h| h == "Bearer synthetic-member") { "member" } else { "a" };
                    Json(json!({"account":{"uuid":user},"organization":{"uuid":"o"}}))
                }),
            )
            .route(
                "/token",
                post(move || {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    let grants = token_grants.clone();
                    async move {
                        grants.lock().unwrap().insert(
                            format!("synthetic-{n}"),
                            chrono::Utc::now().timestamp_millis() + lifetime * 1_000,
                        );
                        Json(json!({"access_token":format!("synthetic-{n}"),"refresh_token":format!("synthetic-refresh-{n}"),"expires_in":lifetime,"scope":"user:inference user:profile"}))
                    }
                }),
            )
            .route(
                "/api/oauth/usage",
                get(|| async { Json(json!({"five_hour":{"utilization":1},"seven_day":{"utilization":3},"extra_usage":{"is_enabled":false}})) }),
            )
            .route(
                "/synthetic/inference",
                get(move |headers: HeaderMap| {
                    let counter = inference_counter.clone();
                    let grants = grants.clone();
                    async move {
                        let generation = counter.load(Ordering::SeqCst);
                        let current = match generation.checked_sub(1) {
                            Some(n) => format!("Bearer synthetic-{n}"),
                            None => "Bearer synthetic-seed".into(),
                        };
                        let authorization = headers.get("authorization").and_then(|h| h.to_str().ok());
                        let expires_at = authorization
                            .and_then(|h| h.strip_prefix("Bearer "))
                            .and_then(|token| grants.lock().unwrap().get(token).copied());
                        let at = chrono::Utc::now().timestamp_millis();
                        let reason = match expires_at {
                            Some(expiry) if expiry <= at => "synthetic_expired",
                            Some(_) if authorization != Some(current.as_str()) => "synthetic_revoked_pre_expiry",
                            Some(_) => return Json(json!({"ok":true,"at":at,"expires_at":expires_at})).into_response(),
                            None => "synthetic_unknown_grant",
                        };
                        (StatusCode::UNAUTHORIZED, Json(json!({"error":{"type":"authentication_error","message":"OAuth token revoked · Please run /login","reason":reason},"at":at,"expires_at":expires_at}))).into_response()
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });
        let server = app::Server::open(app::Config {
            store: app::StoreConfig::File(state.into()),
            key: key.into(),
            allowed_users,
            sso: None,
            metrics_token_hash: None,
            endpoints: Endpoints {
                api: api.clone(),
                token: format!("{api}/token"),
            },
        })
        .await
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = app::router(server.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (origin, server, api)
    });
    Running {
        origin,
        api,
        seed_expires_at,
        refreshes,
        server,
        runtime,
    }
}

#[cfg(unix)]
const LIVE_TOKEN_CHILD: &str = r#"#!/usr/bin/env python3
import hashlib, json, os, signal, subprocess, sys, time, urllib.error, urllib.request
from pathlib import Path
control=Path(os.environ['D3_CONTROL'])
name=os.environ['D3_CHILD']
args=sys.argv[1:]
settings=json.load(open(args[args.index('--settings')+1]))
command=settings['hooks']['Stop'][0]['hooks'][0]['command']
def hook(event):
    subprocess.run(['/bin/sh','-c',command],input=json.dumps({'hook_event_name':event,'session_id':'synthetic-'+name}).encode(),check=True)
def sample(stage):
    request=urllib.request.Request(os.environ['D3_PROVIDER']+'/synthetic/inference',headers={'Authorization':'Bearer '+os.environ['CLAUDE_CODE_OAUTH_TOKEN']})
    try:
        with urllib.request.urlopen(request,timeout=3) as response: status=response.status; body=json.load(response)
    except urllib.error.HTTPError as error: status=error.code; body=json.load(error)
    account=json.load(open(Path(os.environ['CLAUDECTL_SERVER_RUN'])/'session.json'))['account_id']
    result={'pid':os.getpid(),'args':args,'account_id':account,'status':status,'token_sha256':hashlib.sha256(os.environ['CLAUDE_CODE_OAUTH_TOKEN'].encode()).hexdigest(),'provider_at':body['at'],'provider_expires_at':body['expires_at'],'provider_reason':body.get('error',{}).get('reason')}
    (control/(name+'-'+stage+'.json')).write_text(json.dumps(result))
def terminated(*_):
    (control/(name+'-terminated')).touch()
    sys.exit(143)
signal.signal(signal.SIGTERM,terminated)
hook('SessionStart'); hook('UserPromptSubmit')
sample('before')
if name=='live':
    deadline=time.monotonic()+float(os.environ.get('D3_LIVE_SECONDS','20'))
    sampled=set()
    while not (control/'release').exists() and time.monotonic()<deadline:
        for stage in ('status','after'):
            if (control/('sample-'+stage)).exists() and stage not in sampled:
                sample(stage); sampled.add(stage)
        time.sleep(.02)
hook('Stop'); hook('SessionEnd')
"#;

#[cfg(unix)]
struct LiveTokenChild {
    process: Option<std::process::Child>,
    release: std::path::PathBuf,
}

#[cfg(unix)]
impl Drop for LiveTokenChild {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.release, "");
        if let Some(child) = self.process.take() {
            let _ = child.wait_with_output();
        }
    }
}

#[cfg(unix)]
fn live_token_command(
    home: &Path,
    binary: &Path,
    control: &Path,
    api: &str,
    name: &str,
) -> std::process::Command {
    use std::os::unix::fs::PermissionsExt;
    let qualified = home.join(".claudectl/server/qualified-host-config-builds.json");
    std::fs::write(&qualified, json!([{"sha256":claudectl::exec::sha256_file(binary).unwrap(),"platform":std::env::consts::OS,"qualified_at":"test","check":"supervised_host_config"}]).to_string()).unwrap();
    std::fs::set_permissions(&qualified, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("claudectl"));
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("CLAUDECTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env("CLAUDECTL_TEST_RENEW_FAST", "1")
        .env("D3_CONTROL", control)
        .env("D3_PROVIDER", api)
        .env("D3_CHILD", name)
        .args(["server", "run", "work", "--claude"])
        .arg(binary)
        .args(["--", "--resume", "synthetic-session"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    command
}

#[cfg(unix)]
fn wait_for_token_sample(path: &Path) -> serde_json::Value {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < end {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(result) = serde_json::from_slice(&bytes)
        {
            return result;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("synthetic child did not publish {}", path.display());
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum Peer {
    Launch43,
    Acquire41,
    Observe43,
    Observe43AfterExpiry,
}

#[cfg(unix)]
fn live_child_token_case(lifetime: i64, peer: Peer) {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let key = root.path().join("key");
    app::setup(&state, &key).unwrap();
    let server = start_with_lifetime(&state, &key, lifetime);
    let (_, machine) = server.register("synthetic-live-child");
    let http = reqwest::blocking::Client::new();
    let me: serde_json::Value = http
        .get(format!("{}/v1/me", server.origin))
        .bearer_auth(&machine)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let receipt = server
        .runtime
        .block_on(server.server.engine().admit(
            me["id"].as_str().unwrap(),
            "work",
            "synthetic-login",
            claudectl::server::engine::Grant {
                access_token: "synthetic-seed".into(),
                refresh_token: "synthetic-seed-refresh".into(),
                expires_at: server.seed_expires_at,
                scopes: vec!["user:inference".into(), "user:profile".into()],
            },
            None,
        ))
        .unwrap();
    let live_home = tempfile::tempdir().unwrap();
    let next_home = tempfile::tempdir().unwrap();
    connect(live_home.path(), &server.origin, &machine);
    connect(next_home.path(), &server.origin, &machine);
    let binary = root.path().join("synthetic-claude");
    std::fs::write(&binary, LIVE_TOKEN_CHILD).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let control = root.path().join("control");
    std::fs::create_dir(&control).unwrap();
    let mut command = live_token_command(live_home.path(), &binary, &control, &server.api, "live");
    if matches!(peer, Peer::Observe43AfterExpiry) {
        command
            .env("D3_LIVE_SECONDS", "90")
            .env("CLAUDECTL_RESTART_MAX_WAIT_SECS", "1");
    }
    let mut live = LiveTokenChild {
        process: Some(command.spawn().unwrap()),
        release: control.join("release"),
    };
    let before = wait_for_token_sample(&control.join("live-before.json"));
    assert_eq!(before["status"], 200);
    let exchanges_after_start = server.refreshes.load(Ordering::SeqCst);
    let observe = || -> serde_json::Value {
        http.post(format!("{}/v2/anthropic/token", server.origin))
            .bearer_auth(&machine)
            .json(&json!({"account_id":receipt.account_id,"observe":true}))
            .send()
            .unwrap()
            .json()
            .unwrap()
    };
    let held = observe();
    std::thread::sleep(std::time::Duration::from_millis(350));
    assert_eq!(
        server.refreshes.load(Ordering::SeqCst),
        exchanges_after_start,
        "an observing request or the busy monitor refreshed the grant"
    );
    // A top-level usage refresh must not rotate an unexpired server grant.
    let status = claudectl(live_home.path(), &["status", "--refresh", "--json"]);
    let status: serde_json::Value = serde_json::from_str(&ok(&status)).unwrap();
    assert_eq!(status["server"]["state"], "connected");
    assert_eq!(status["accounts"].as_array().unwrap().len(), 0);
    let remote = status["server"]["accounts"].as_array().unwrap();
    assert_eq!(remote.len(), 1);
    assert_eq!(remote[0]["alias"], "work");
    assert_eq!(remote[0]["error"], serde_json::Value::Null);
    assert_eq!(remote[0]["fresh"], true);
    std::fs::write(control.join("sample-status"), "").unwrap();
    let after_status = wait_for_token_sample(&control.join("live-status.json"));
    assert_eq!(after_status["status"], 200);
    assert_eq!(after_status["pid"], before["pid"]);
    assert_eq!(after_status["token_sha256"], before["token_sha256"]);
    assert_eq!(
        server.refreshes.load(Ordering::SeqCst),
        exchanges_after_start,
        "top-level status --refresh rotated the server-held grant"
    );
    assert_eq!(observe()["revision"], held["revision"]);
    eprintln!(
        "synthetic status --refresh: lifetime={lifetime}s, exchanges={exchanges_after_start} unchanged, revision unchanged, same live child/token, HTTP 200; no local profiles"
    );
    let expired_control = matches!(peer, Peer::Observe43AfterExpiry);
    if expired_control {
        let remaining = server.seed_expires_at - chrono::Utc::now().timestamp_millis();
        if remaining > 0 {
            std::thread::sleep(std::time::Duration::from_millis(remaining as u64 + 100));
        }
        let rejected = http
            .get(format!("{}/synthetic/inference", server.api))
            .bearer_auth(held["access_token"].as_str().unwrap())
            .send()
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
        let rejected: serde_json::Value = rejected.json().unwrap();
        assert_eq!(rejected["error"]["reason"], "synthetic_expired");
        assert!(rejected["at"].as_i64().unwrap() >= server.seed_expires_at);
    }
    let request_at = chrono::Utc::now().timestamp_millis();
    let latest = match peer {
        Peer::Launch43 => {
            let next = live_token_command(next_home.path(), &binary, &control, &server.api, "next")
                .output()
                .unwrap();
            assert!(
                next.status.success(),
                "{}",
                String::from_utf8_lossy(&next.stderr)
            );
            wait_for_token_sample(&control.join("next-before.json"))
        }
        Peer::Acquire41 | Peer::Observe43 | Peer::Observe43AfterExpiry => {
            let legacy = matches!(peer, Peer::Acquire41);
            let (_, peer_machine) = server.register(if legacy {
                "synthetic-v041-caller"
            } else {
                "synthetic-v043-caller"
            });
            // v0.1.41 Client::acquire(id, None), unchanged on that released tag.
            let request = if legacy {
                json!({"account_id":receipt.account_id,"previous_revision":null})
            } else {
                json!({"account_id":receipt.account_id,"observe":true})
            };
            let access: serde_json::Value = http
                .post(format!("{}/v2/anthropic/token", server.origin))
                .bearer_auth(peer_machine)
                .json(&request)
                .send()
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .unwrap();
            let response = http
                .get(format!("{}/synthetic/inference", server.api))
                .bearer_auth(access["access_token"].as_str().unwrap())
                .send()
                .unwrap();
            json!({"status":response.status().as_u16()})
        }
    };
    let exchanges_after_next = server.refreshes.load(Ordering::SeqCst);
    let current = observe();
    std::fs::write(control.join("sample-after"), "").unwrap();
    let recovered_by = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let after = loop {
        let sample = wait_for_token_sample(&control.join("live-after.json"));
        if !expired_control || sample["pid"] != before["pid"] {
            break sample;
        }
        assert!(
            std::time::Instant::now() < recovered_by,
            "the expired busy child did not resume"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let status = claudectl(live_home.path(), &["server", "status", "work", "--json"]);
    let status: serde_json::Value = serde_json::from_str(&ok(&status)).unwrap();
    assert_eq!(status.get("error"), Some(&serde_json::Value::Null));
    assert_eq!(status["stale"], false);
    assert_eq!(status["data"]["seven_day"]["utilization"], 3);
    assert_eq!(
        server.refreshes.load(Ordering::SeqCst),
        exchanges_after_next,
        "status or observing a successor refreshed the grant"
    );
    assert!(live.process.as_mut().unwrap().try_wait().unwrap().is_none());
    if expired_control {
        assert_ne!(before["pid"], after["pid"]);
        assert_ne!(before["token_sha256"], after["token_sha256"]);
        assert!(control.join("live-terminated").exists());
        assert_eq!(after["account_id"], receipt.account_id);
        let args = after["args"].as_array().unwrap();
        let resume = args.iter().position(|arg| arg == "--resume").unwrap();
        assert_eq!(args[resume + 1], "synthetic-live");
        let journal = std::fs::read_to_string(
            live_home
                .path()
                .join(".claudectl/server/restart-decisions.jsonl"),
        )
        .unwrap();
        let forced: Vec<serde_json::Value> = journal
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|row| row["event"] == "restart_forced")
            .collect();
        assert_eq!(forced.len(), 1);
        assert_eq!(forced[0]["cause"], "renewal");
        assert!(forced[0]["auth_failed_at"].is_null());
    } else {
        assert_eq!(before["pid"], after["pid"]);
        assert_eq!(before["token_sha256"], after["token_sha256"]);
        assert!(!control.join("live-terminated").exists());
    }
    assert_eq!(latest["status"], 200);
    let revision_changed = held["revision"] != current["revision"];
    let metrics = http
        .get(format!("{}/metrics", server.origin))
        .send()
        .unwrap()
        .text()
        .unwrap();
    let rotations: Vec<_> = metrics
        .lines()
        .filter(|line| line.starts_with("claudectl_token_rotations_total{"))
        .collect();
    for reason in ["forced", "migration"] {
        assert!(rotations.contains(
            &format!("claudectl_token_rotations_total{{reason=\"{reason}\"}} 0").as_str()
        ));
    }
    assert!(
        rotations.contains(
            &format!(
                "claudectl_token_rotations_total{{reason=\"expired\"}} {}",
                u8::from(expired_control)
            )
            .as_str()
        )
    );
    eprintln!(
        "{}",
        json!({"case":"D3-FAIL-0143","version":env!("CARGO_PKG_VERSION"),"peer":format!("{peer:?}"),"request_at":request_at,"held_expires_at":held["expires_at"],"before":before,"after":after,"successor_status":latest["status"],"held_revision":held["revision"],"current_revision":current["revision"],"revision_changed":revision_changed,"server_error":status["error"],"server_stale":status["stale"],"exchanges_before":exchanges_after_start,"exchanges_after":exchanges_after_next,"rotations":rotations})
    );
    drop(live); // Release the synthetic child normally before the RED assertion.
    assert_eq!(
        after["status"], 200,
        "the managed child has no usable grant: peer={peer:?}, lifetime={lifetime}, revision_changed={revision_changed}, exchanges={exchanges_after_start}->{exchanges_after_next}, rotations={rotations:?}"
    );
}

#[test]
#[cfg(unix)]
fn a_new_session_does_not_revoke_the_grant_a_live_child_holds() {
    live_child_token_case(120, Peer::Launch43);
}

#[test]
#[cfg(unix)]
fn a_new_session_outside_the_margin_keeps_the_live_child_usable() {
    live_child_token_case(3600, Peer::Launch43);
}

#[test]
#[cfg(unix)]
fn a_legacy_same_account_request_does_not_revoke_a_busy_current_child() {
    live_child_token_case(120, Peer::Acquire41);
}

#[test]
#[cfg(unix)]
fn an_observing_same_account_request_keeps_a_busy_current_child_usable() {
    live_child_token_case(120, Peer::Observe43);
}

#[test]
#[cfg(unix)]
fn a_legacy_request_outside_the_margin_keeps_the_busy_current_child_usable() {
    live_child_token_case(3600, Peer::Acquire41);
}

#[test]
#[cfg(unix)]
fn natural_expiry_rejects_a_busy_snapshot_without_a_legacy_caller() {
    // Real admission requires more than 60 seconds of remaining lifetime.
    live_child_token_case(65, Peer::Observe43AfterExpiry);
}

/// Write the files `claudectl server connect` leaves behind, without the browser step.
fn connect(home: &Path, origin: &str, token: &str) {
    let me: serde_json::Value = reqwest::blocking::Client::new()
        .get(format!("{origin}/v1/me"))
        .bearer_auth(token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let dir = home.join(".claudectl").join("server");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("connection.json"),
        json!({"server":origin,"user_id":me["id"],"token_file":dir.join("machine.json")})
            .to_string(),
    )
    .unwrap();
    std::fs::write(dir.join("machine.json"), json!(token).to_string()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["connection.json", "machine.json"] {
            std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
    }
}

fn claudectl(home: &Path, args: &[&str]) -> std::process::Output {
    Command::cargo_bin("claudectl")
        .unwrap()
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("CLAUDECTL_ALLOW_INSECURE_LOOPBACK", "1")
        .args(args)
        .output()
        .unwrap()
}

fn ok(output: &std::process::Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn service_issue_refuses_an_enabled_user_outside_the_server_allow_list() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let key = root.path().join("key");
    app::setup(&state, &key).unwrap();
    let server = start(&state, &key);
    let (_, human) = server.register("human-machine");
    let (_, other) = server
        .runtime
        .block_on(app::register(
            server.server.store(),
            "other@sawmills.ai",
            "other-machine",
        ))
        .unwrap();
    let http = reqwest::blocking::Client::new();
    let me: serde_json::Value = http
        .get(format!("{}/v1/me", server.origin))
        .bearer_auth(&human)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let refused_access = http
        .get(format!("{}/v1/devices", server.origin))
        .bearer_auth(&other)
        .send()
        .unwrap()
        .status();
    assert_eq!(refused_access, 403);
    // Registration returns the machine ID; company-user IDs come from the admin list.
    drop(server);
    let users = Command::cargo_bin("claudectl-server")
        .unwrap()
        .arg("users")
        .arg("--state")
        .arg(&state)
        .arg("--key-file")
        .arg(&key)
        .env_remove("DATABASE_URL")
        .output()
        .unwrap();
    let users = ok(&users);
    let other_user = users
        .lines()
        .find_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            (fields.get(1) == Some(&"other@sawmills.ai")).then_some(fields)
        })
        .unwrap();
    assert_eq!(other_user[2], "true");
    let issue = |user: &str| {
        Command::cargo_bin("claudectl-server")
            .unwrap()
            .args([
                "service-account",
                "issue",
                user,
                "--allow-user",
                "AMIR@SAWMILLS.AI",
                "--state",
            ])
            .arg(&state)
            .arg("--key-file")
            .arg(&key)
            .env_remove("DATABASE_URL")
            .output()
            .unwrap()
    };
    let good = issue(me["id"].as_str().unwrap());
    let token = ok(&good).trim().to_owned();
    let refused = issue(other_user[0]);
    assert!(!refused.status.success());
    assert!(
        refused.stdout.is_empty(),
        "refused issuance emitted a bearer"
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("company user is not allowed by --allow-user")
    );
    let server = start(&state, &key);
    assert_eq!(
        http.get(format!("{}/v1/me", server.origin))
            .bearer_auth(token)
            .send()
            .unwrap()
            .status(),
        200,
        "refused issuance rotated the valid shared bearer"
    );
}

#[test]
fn shared_service_issue_rotates_the_only_job_credential_without_a_token_file() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let key = root.path().join("key");
    app::setup(&state, &key).unwrap();
    let server = start(&state, &key);
    let (_, human) = server.register("human-machine");
    let me: serde_json::Value = reqwest::blocking::Client::new()
        .get(format!("{}/v1/me", server.origin))
        .bearer_auth(&human)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let user = me["id"].as_str().unwrap().to_owned();
    drop(server); // File-store administration holds the ordinary exclusive process lock.
    let issue = |user: &str| {
        Command::cargo_bin("claudectl-server")
            .unwrap()
            .args(["service-account", "issue", user, "--state"])
            .arg(&state)
            .arg("--key-file")
            .arg(&key)
            .args(["--allow-user", AMIR])
            .env_remove("DATABASE_URL")
            .output()
            .unwrap()
    };
    let first = issue(&user);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(
        first
            .stdout
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .count(),
        1
    );
    let first = String::from_utf8(first.stdout).unwrap().trim().to_owned();
    assert_eq!(first.len(), 64);
    let refused = issue("missing-company-user");
    assert!(!refused.status.success());
    assert!(
        refused.stdout.is_empty(),
        "failed issuance emitted a credential"
    );
    let server = start(&state, &key);
    let status = |server: &Running, token: &str| {
        reqwest::blocking::Client::new()
            .get(format!("{}/v1/me", server.origin))
            .bearer_auth(token)
            .send()
            .unwrap()
            .status()
    };
    assert_eq!(status(&server, &first), 200);
    assert_eq!(server.refreshes.load(Ordering::SeqCst), 0);
    drop(server);
    let second = issue(&user);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        second
            .stdout
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .count(),
        1
    );
    let second = String::from_utf8(second.stdout).unwrap().trim().to_owned();
    assert_eq!(second.len(), 64);
    assert!(
        first != second,
        "rotation retained the old shared credential"
    );
    let server = start(&state, &key);
    assert_eq!(status(&server, &first), 401);
    assert_eq!(status(&server, &second), 200);
    assert_eq!(status(&server, &human), 200);
    assert_eq!(server.refreshes.load(Ordering::SeqCst), 0);
    let sealed = std::fs::read(state.join("state.enc")).unwrap();
    for token in [&first, &second] {
        assert!(
            !sealed
                .windows(token.len())
                .any(|bytes| bytes == token.as_bytes())
        );
    }
}

#[test]
fn a_machine_lists_refreshes_removes_and_revokes_through_the_server() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let key = root.path().join("key");
    app::setup(&state, &key).unwrap();
    let server = start(&state, &key);
    let (_mac_id, mac) = server.register("mac");
    let (devbox_id, devbox) = server.register("devbox");
    let expires_at = chrono::Utc::now().timestamp_millis() + 3_600_000;
    let receipt: serde_json::Value = reqwest::blocking::Client::new()
        .post(format!("{}/v2/anthropic/migrations", server.origin))
        .bearer_auth(&mac)
        .json(&json!({"alias":"work","migration_id":"m-1","exclusive_owner":true,
            "grant":{"access_token":"migrated","refresh_token":"migrated-refresh","expires_at":expires_at,"scopes":["user:inference","user:profile"]}}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(receipt["account_id"].is_string(), "{receipt}");
    assert_eq!(server.refreshes.load(Ordering::SeqCst), 1);

    let mac_home = tempfile::tempdir().unwrap();
    let devbox_home = tempfile::tempdir().unwrap();
    connect(mac_home.path(), &server.origin, &mac);
    connect(devbox_home.path(), &server.origin, &devbox);

    let accounts = ok(&claudectl(
        devbox_home.path(),
        &["server", "accounts", "--json"],
    ));
    assert!(accounts.contains("\"alias\":\"work\""), "{accounts}");
    // Without --json: a table.
    let table = ok(&claudectl(devbox_home.path(), &["server", "accounts"]));
    assert!(
        table.contains("work") && table.contains("Account"),
        "{table}"
    );
    ok(&claudectl(
        mac_home.path(),
        &["server", "refresh-access", "work"],
    ));
    assert_eq!(server.refreshes.load(Ordering::SeqCst), 2);

    ok(&claudectl(
        mac_home.path(),
        &["server", "revoke", &devbox_id],
    ));
    assert!(
        !claudectl(devbox_home.path(), &["server", "accounts"])
            .status
            .success()
    );

    ok(&claudectl(mac_home.path(), &["server", "remove", "work"]));
    let accounts = ok(&claudectl(
        mac_home.path(),
        &["server", "accounts", "--json"],
    ));
    assert_eq!(accounts.trim(), "[]");
    assert!(
        !claudectl(mac_home.path(), &["server", "refresh-access", "work"])
            .status
            .success()
    );
}

#[cfg(unix)]
#[test]
fn personal_loan_cli_runs_one_job_without_replacing_or_falling_back_to_the_machine() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let key = root.path().join("key");
    app::setup(&state, &key).unwrap();
    let server = start(&state, &key);
    let (_, machine) = server.register("owner");
    let home = root.path().join("owner");
    connect(&home, &server.origin, &machine);
    let connection = home.join(".claudectl/server/connection.json");
    let saved = std::fs::read(&connection).unwrap();
    let user: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    server
        .runtime
        .block_on(server.server.engine().admit(
            user["user_id"].as_str().unwrap(),
            "reviewer@example.com",
            "login",
            claudectl::server::engine::Grant {
                access_token: "synthetic-seed".into(),
                refresh_token: "synthetic-seed-refresh".into(),
                expires_at: server.seed_expires_at,
                scopes: vec!["user:inference".into(), "user:profile".into()],
            },
            None,
        ))
        .unwrap();

    let path = root.path().join("job token");
    let lend = || {
        claudectl(
            &home,
            &[
                "loans",
                "lend",
                "reviewer",
                "--for",
                "30m",
                "--out",
                path.to_str().unwrap(),
            ],
        )
    };
    for invalid in ["0", "0d", "40000000000000000000m", "18446744073709551615s"] {
        assert!(
            !claudectl(&home, &["loans", "lend", "reviewer", "--for", invalid])
                .status
                .success()
        );
    }
    let issued = lend();
    let receipt = ok(&issued);
    assert!(receipt.contains("CLAUDECTL_LOAN_FILE='"));
    assert!(receipt.contains("claudectl run reviewer@example.com"));
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let secret = std::fs::read_to_string(&path).unwrap();
    assert!(!lend().status.success());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), secret);
    let list = || ok(&claudectl(&home, &["server", "loans", "list", "--json"]));
    let listed = list();
    let rows: serde_json::Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    let id = rows[0]["id"].as_str().unwrap();
    assert!(receipt.contains(id));
    for output in [
        &receipt[..],
        &listed[..],
        &String::from_utf8_lossy(&issued.stderr),
    ] {
        for sensitive in [secret.trim(), &machine, "synthetic-seed"] {
            assert!(!output.contains(sensitive), "secret in loan output");
        }
    }

    let job = root.path().join("job");
    let configure = |dir: &Path, loan: &Path| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_claudectl"));
        cmd.env_clear()
            .env("HOME", dir)
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("CLAUDECTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env("CLAUDECTL_SERVER_URL", &server.origin)
            .env("CLAUDECTL_LOAN_FILE", loan);
        cmd
    };
    let status = || {
        configure(&job, &path)
            .args(["status", "--json"])
            .output()
            .unwrap()
    };
    let text = ok(&status());
    assert!(text.contains("reviewer@example.com"));
    assert!(!text.contains(secret.trim()));
    let binary = job.join("claude");
    std::fs::write(
        &binary,
        r#"#!/bin/sh
test "$CLAUDE_CODE_OAUTH_TOKEN" = synthetic-seed || exit 7
test -z "$CLAUDECTL_SERVICE_TOKEN" || exit 8
echo job-completed
"#,
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let qualified = job.join(".claudectl/server/qualified-host-config-builds.json");
    std::fs::create_dir_all(qualified.parent().unwrap()).unwrap();
    std::fs::write(
        &qualified,
        json!([{
            "sha256":claudectl::exec::sha256_file(&binary).unwrap(),
            "platform":std::env::consts::OS,"qualified_at":"test","check":"supervised_host_config"
        }])
        .to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&qualified, std::fs::Permissions::from_mode(0o600)).unwrap();
    let run = || {
        configure(&job, &path)
            .args(["run", "reviewer", "--claude"])
            .arg(&binary)
            .args(["--", "-p", "synthetic prompt"])
            .output()
            .unwrap()
    };
    assert!(ok(&run()).contains("job-completed"));
    assert!(!job.join(".claudectl/server/machine.json").exists());
    assert_eq!(server.refreshes.load(Ordering::SeqCst), 0);

    let linked = root.path().join("symlink");
    symlink(&path, &linked).unwrap();
    let mut conflict = configure(&home, &path);
    conflict.env("CLAUDECTL_SERVICE_TOKEN", &machine);
    for mut cmd in [
        configure(&home, &linked),
        configure(&home, &root.path().join("missing")),
        conflict,
    ] {
        assert!(
            !cmd.args(["server", "accounts"])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!status().status.success());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    ok(&claudectl(&home, &["loans", "end", id]));
    assert_eq!(list().trim(), "[]");
    assert!(!run().status.success());
    let expired = configure(&home, &path)
        .args(["server", "accounts"])
        .output()
        .unwrap();
    assert!(!expired.status.success());
    assert!(expired.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&expired.stderr).contains(secret.trim()));
    assert_eq!(std::fs::read(&connection).unwrap(), saved);
    assert!(ok(&claudectl(&home, &["server", "accounts"])).contains("reviewer@example.com"));

    let receipt = ok(&claudectl(&home, &["loans", "lend", "reviewer"]));
    assert!(receipt.contains("never"));
    let loans: serde_json::Value = serde_json::from_str(&list()).unwrap();
    assert_eq!(loans[0].get("expires_at"), Some(&serde_json::Value::Null));
    let id = loans[0]["id"].as_str().unwrap();
    let default = home
        .join(".claudectl/server/loans")
        .join(format!("{id}.token"));
    assert!(receipt.contains(default.to_str().unwrap()));
    assert_eq!(
        std::fs::metadata(&default).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        configure(&job, &default)
            .args(["server", "accounts"])
            .output()
            .unwrap()
            .status
            .success()
    );
    ok(&claudectl(&home, &["loans", "end", id]));
    let missing = claudectl(&home, &["loans", "end", id]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no active loan"));
}

#[cfg(unix)]
#[test]
fn named_loan_cli_runs_and_selects_from_the_second_login_without_a_file() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let key = root.path().join("key");
    app::setup(&state, &key).unwrap();
    let alternate = "alternate@example.com";
    let server = start_for_users(&state, &key, 3600, vec![AMIR.into(), alternate.into()]);
    let (_, machine) = server.register("owner");
    let (_, second) = server
        .runtime
        .block_on(app::register(server.server.store(), alternate, "second"))
        .unwrap();
    let home = root.path().join("owner");
    let other = root.path().join("alternate");
    connect(&home, &server.origin, &machine);
    connect(&other, &server.origin, &second);
    let user: serde_json::Value = serde_json::from_slice(
        &std::fs::read(home.join(".claudectl/server/connection.json")).unwrap(),
    )
    .unwrap();
    server
        .runtime
        .block_on(server.server.engine().admit(
            user["user_id"].as_str().unwrap(),
            "reviewer@example.com",
            "login",
            claudectl::server::engine::Grant {
                access_token: "synthetic-seed".into(),
                refresh_token: "synthetic-seed-refresh".into(),
                expires_at: server.seed_expires_at,
                scopes: vec!["user:inference".into(), "user:profile".into()],
            },
            None,
        ))
        .unwrap();
    let issue = |args: &[&str]| {
        let mut command = vec!["loans", "lend", "reviewer", "--to", alternate];
        command.extend_from_slice(args);
        claudectl(&home, &command)
    };
    assert!(!issue(&["--out", "should-not-exist"]).status.success());
    assert!(!issue(&["--no-expiry", "--for", "1d"]).status.success());
    assert_eq!(
        ok(&claudectl(&home, &["loans", "list", "--json"])).trim(),
        "[]"
    );
    let receipt = ok(&issue(&[]));
    // A grant without a deadline survives a process restart. Reuse the exact
    // same machine credentials at the fixture's new loopback address.
    drop(server);
    let server = start_for_users(&state, &key, 3600, vec![AMIR.into(), alternate.into()]);
    connect(&home, &server.origin, &machine);
    connect(&other, &server.origin, &second);
    let alias = "amir/reviewer@example.com";
    assert!(receipt.contains("claudectl run amir/reviewer@example.com"));
    assert!(receipt.contains("never"));
    assert!(receipt.contains(alternate));
    let incoming = || ok(&claudectl(&other, &["loans", "list", "--json"]));
    let rows = incoming();
    let loans: serde_json::Value = serde_json::from_str(&rows).unwrap();
    assert_eq!(loans[0]["borrowed"], true);
    assert_eq!(loans[0]["borrowed_as"], alias);
    let id = loans[0]["id"].as_str().unwrap();
    assert!(receipt.contains(id));
    for output in [&receipt, &rows, &ok(&claudectl(&other, &["loans", "list"]))] {
        for secret in [
            "CLAUDECTL_LOAN_FILE",
            "ctl_loan_",
            &machine,
            &second,
            "synthetic-seed",
        ] {
            assert!(!output.contains(secret));
        }
    }
    for dir in [&home, &other] {
        assert!(!dir.join(".claudectl/server/loans").exists());
    }
    assert_eq!(
        ok(&claudectl(&other, &["server", "accounts", "--json"])).trim(),
        "[]"
    );
    let member: serde_json::Value = serde_json::from_slice(
        &std::fs::read(other.join(".claudectl/server/connection.json")).unwrap(),
    )
    .unwrap();
    server
        .runtime
        .block_on(server.server.engine().admit(
            member["user_id"].as_str().unwrap(),
            "mine",
            "member-login",
            claudectl::server::engine::Grant {
                access_token: "synthetic-member".into(),
                refresh_token: "synthetic-member-refresh".into(),
                expires_at: server.seed_expires_at,
                scopes: vec!["user:inference".into(), "user:profile".into()],
            },
            None,
        ))
        .unwrap();
    assert!(
        !claudectl(&other, &["loans", "link", id, "reviewer@example.com"])
            .status
            .success()
    );
    let linked = ok(&claudectl(&other, &["loans", "link", id, "mine"]));
    assert!(linked.contains("claudectl run amir/reviewer@example.com"));
    assert!(ok(&claudectl(&other, &["server", "accounts", "--json"])).contains(alias));
    assert!(ok(&claudectl(&other, &["status", "amir/reviewer", "--json"])).contains(alias));
    assert!(ok(&claudectl(&other, &["server", "status", alias, "--json"])).contains("five_hour"));
    assert!(
        ok(&claudectl(
            &other,
            &["server", "status", alias, "--cached", "--json"]
        ))
        .contains("five_hour")
    );
    for args in [
        &["loans", "lend", alias][..],
        &["server", "remove", alias],
        &["rm", alias, "--yes"],
        &["renew", alias, "--no-browser"],
        &["server", "refresh-access", alias],
    ] {
        let refusal = claudectl(&other, args);
        assert!(!refusal.status.success());
        assert!(
            String::from_utf8_lossy(&refusal.stderr).contains(&format!("claudectl loans end {id}"))
        );
    }
    let binary = other.join("claude");
    std::fs::write(
        &binary,
        r#"#!/bin/sh
test "$CLAUDE_CODE_OAUTH_TOKEN" = synthetic-member || exit 7
test -z "$CLAUDECTL_LOAN_FILE" || exit 8
echo named-loan-completed
"#,
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let qualified = other.join(".claudectl/server/qualified-host-config-builds.json");
    std::fs::write(
        &qualified,
        json!([{
            "sha256":claudectl::exec::sha256_file(&binary).unwrap(),
            "platform":std::env::consts::OS,"qualified_at":"test","check":"supervised_host_config"
        }])
        .to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&qualified, std::fs::Permissions::from_mode(0o600)).unwrap();
    let run = || {
        claudectl(
            &other,
            &[
                "run",
                "amir/reviewer",
                "--claude",
                binary.to_str().unwrap(),
                "--",
                "-p",
                "test",
            ],
        )
    };
    assert!(ok(&run()).contains("named-loan-completed"));
    assert_eq!(server.refreshes.load(Ordering::SeqCst), 0);
    let select = Command::cargo_bin("claudectl")
        .unwrap()
        .env_clear()
        .env("HOME", &other)
        .env("PATH", format!("{}:/usr/bin:/bin", other.display()))
        .env("CLAUDECTL_ALLOW_INSECURE_LOOPBACK", "1")
        .args(["use", "amir/reviewer"])
        .output()
        .unwrap();
    assert!(ok(&select).contains(alias));
    assert_eq!(
        serde_json::from_slice::<String>(
            &std::fs::read(other.join(".claudectl/server/machine.json")).unwrap()
        )
        .unwrap(),
        second
    );
    ok(&claudectl(&other, &["loans", "end", id]));
    assert!(!run().status.success());
    assert_eq!(incoming().trim(), "[]");
    let remaining: serde_json::Value =
        serde_json::from_str(&ok(&claudectl(&other, &["server", "accounts", "--json"]))).unwrap();
    assert_eq!(remaining.as_array().unwrap().len(), 1);
    assert_eq!(remaining[0]["alias"], "mine");
    for args in [
        &["--for", "30d"][..],
        &["--for", "unlimited"],
        &["--no-expiry"],
    ] {
        let receipt = ok(&issue(args));
        let rows: serde_json::Value = serde_json::from_str(&incoming()).unwrap();
        let expiry = &rows[0]["expires_at"];
        if args.last() == Some(&"30d") {
            assert!(
                expiry.as_i64().unwrap()
                    > chrono::Utc::now().timestamp_millis() + 29 * 86_400_000i64
            );
        } else {
            assert!(receipt.contains("never"));
            assert!(expiry.is_null());
        }
        ok(&claudectl(
            &home,
            &["loans", "end", rows[0]["id"].as_str().unwrap()],
        ));
    }
}

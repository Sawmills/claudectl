#![cfg(all(feature = "server", target_os = "linux"))]
//! SAW-12677: the short names the compact view shows work in `renew` and `status`.
//! A scripted account server; synthetic data only.
use assert_cmd::Command;
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

const ACCOUNT: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

/// The body of every login start request.
type Logins = Arc<Mutex<Vec<Value>>>;

async fn accounts() -> Json<Value> {
    Json(json!([{"provider": "anthropic", "account_id": ACCOUNT,
        "alias": "amir2@sawmills.ai",
        "identity": {"account_uuid": "claude-account", "organization_uuid": "claude-org"},
        "available": true}]))
}

async fn usage() -> Json<Value> {
    Json(json!({
        "data": {"five_hour": {"utilization": 3}, "seven_day": {"utilization": 1},
            "extra_usage": {"is_enabled": false}},
        "observed_at": chrono::Utc::now().timestamp_millis(),
        "next_retry_at": 0, "stale": false, "error": null,
    }))
}

async fn remove() -> StatusCode {
    StatusCode::NO_CONTENT
}

/// Records the request, then refuses it: the test needs only what the CLI asked for.
async fn login_start(
    State(logins): State<Logins>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    logins.lock().unwrap().push(body);
    (StatusCode::CONFLICT, Json(json!({"error": "test_stop"})))
}

fn private_write(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

struct Env {
    home: tempfile::TempDir,
    logins: Logins,
}

impl Env {
    fn new() -> Self {
        Self::with_usage(None)
    }
    fn with_usage(observation: Option<Value>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let logins = Logins::default();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let usage_route = match observation {
            Some(body) => get(move || {
                let body = body.clone();
                async move { Json(body) }
            }),
            None => get(usage),
        };
        let app = Router::new()
            .route("/v2/anthropic/accounts", get(accounts))
            .route("/v2/anthropic/usage", usage_route)
            .route("/v2/anthropic/login/start", post(login_start))
            .route("/v2/anthropic/accounts/{id}", axum::routing::delete(remove))
            .with_state(logins.clone());
        std::thread::spawn(move || {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    axum::serve(listener, app).await.unwrap();
                });
        });
        let server = home.path().join(".claudectl/server");
        private_write(
            &server.join("connection.json"),
            &json!({"server": origin, "user_id": "person", "token_file": server.join("machine.json")})
                .to_string(),
        );
        private_write(
            &server.join("machine.json"),
            &json!("synthetic-machine").to_string(),
        );
        Self { home, logins }
    }
    fn claudectl(&self, args: &[&str]) -> std::process::Output {
        self.with_path(args, std::ffi::OsStr::new("/usr/local/bin:/usr/bin:/bin"))
    }
    fn with_path(&self, args: &[&str], path: &std::ffi::OsStr) -> std::process::Output {
        Command::cargo_bin("claudectl")
            .unwrap()
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", path)
            .env("CLAUDECTL_ALLOW_INSECURE_LOOPBACK", "1")
            .args(args)
            .output()
            .unwrap()
    }
    fn claude_path(&self, shim_first: bool) -> std::ffi::OsString {
        use std::os::unix::fs::PermissionsExt;
        let real_dir = self.home.path().join("real-bin");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("claude");
        std::fs::write(&real, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut dirs = vec![real_dir, "/usr/bin".into(), "/bin".into()];
        if shim_first {
            dirs.insert(0, self.home.path().join(".local/claudectl/bin"));
        }
        std::env::join_paths(dirs).unwrap()
    }
}

#[test]
fn status_shows_read_only_limit_reset_offers_from_the_server() {
    let data: Value =
        serde_json::from_str(include_str!("fixtures/limit-reset-offers.json")).unwrap();
    let env = Env::with_usage(Some(json!({
        "data": data,
        "observed_at": chrono::Utc::now().timestamp_millis(),
        "next_retry_at": 0, "stale": false, "error": null
    })));
    for args in [&["status"][..], &["status", "--details"]] {
        let output = env.claudectl(args);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("2 resets"), "{text}");
        assert!(text.contains("5-hour + weekly"), "{text}");
        assert!(text.contains("2099-10-22"), "{text}");
        assert!(text.contains("/limit-reset"), "{text}");
        assert!(!text.contains("synthetic-grant-not-for-display"));
        assert!(!text.contains("provider-label-not-for-display"));
    }
    let output = env.claudectl(&["status", "--json"]);
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!report["next"].as_str().unwrap().is_empty());
    assert_eq!(
        report["server"]["accounts"][0]["limit_reset_offers"][0]["resets_left"],
        2
    );
}

#[test]
fn status_shows_fable_and_anytime_limit_reset_offers_without_ids() {
    let data: Value =
        serde_json::from_str(include_str!("fixtures/limit-reset-offers-v2.json")).unwrap();
    let env = Env::with_usage(Some(json!({
        "data": data,
        "observed_at": chrono::Utc::now().timestamp_millis(),
        "next_retry_at": 0, "stale": false, "error": null
    })));
    let output = env.claudectl(&["status"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("weekly + Fable weekly"), "{text}");
    assert!(text.contains("2099-12-10"), "{text}");
    assert!(text.contains("2100-03-09"), "{text}");
    assert!(text.contains("gives back weekly"), "{text}");
    assert!(!text.contains("not-for-display"), "{text}");
    let json_out = env.claudectl(&["status", "--json"]);
    assert!(json_out.status.success());
    let report: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    let offers = report["server"]["accounts"][0]["limit_reset_offers"]
        .as_array()
        .unwrap();
    assert_eq!(offers.len(), 2);
    assert!(!report.to_string().contains("not-for-display"));
}

#[test]
fn status_labels_paused_future_and_currently_unusable_reset_offers() {
    let mut data: Value =
        serde_json::from_str(include_str!("fixtures/limit-reset-offers.json")).unwrap();
    data["cedar_ember"]["grants"][0]["paused"] = json!(true);
    data["cedar_ember"]["grants"][0]["usable_now"] = json!(false);
    data["cedar_ember"]["grants"][0]["starts_at"] = json!("2099-01-01T00:00:00Z");
    let env = Env::with_usage(Some(
        json!({"data":data,"observed_at":chrono::Utc::now().timestamp_millis(),"next_retry_at":0,"stale":false,"error":null}),
    ));
    for args in [&["status"][..], &["status", "--details"]] {
        let output = env.claudectl(args);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        for label in ["2 resets", "paused", "not usable now", "starts 2099-01-01"] {
            assert!(text.contains(label), "missing {label}: {text}");
        }
    }
}

#[test]
fn status_ignores_absent_empty_malformed_and_expired_reset_metadata() {
    for cedar in [
        None,
        Some(Value::Null),
        Some(json!("unexpected")),
        Some(json!({"grants": "unexpected"})),
        Some(json!({"eligible": false, "grants": [{"resets_left": 2}]})),
        Some(json!({"grants": [{"resets_left": 0}, {"resets_left": "two"}, null]})),
        Some(json!({"grants": [{"resets_left": 2, "ends_at": "2000-01-01T00:00:00Z"}]})),
    ] {
        let mut data = json!({"five_hour": {"utilization": 3}, "seven_day": {"utilization": 1}, "extra_usage": {"is_enabled": false}});
        if let Some(cedar) = cedar {
            data["cedar_ember"] = cedar;
        }
        let env = Env::with_usage(Some(
            json!({"data":data, "observed_at":chrono::Utc::now().timestamp_millis(), "next_retry_at":0, "stale":false, "error":null}),
        ));
        let output = env.claudectl(&["status"]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("ready"), "{text}");
        assert!(!text.contains("Limit resets"), "{text}");
        assert!(!text.contains("/limit-reset"), "{text}");
        let output = env.claudectl(&["status", "--json"]);
        assert!(output.status.success());
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(report["server"]["accounts"][0]["limit_reset_offers"].is_array());
        assert!(
            report["server"]["accounts"][0]["limit_reset_offers"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            report["server"]["accounts"][0]["windows"]["five_hour"]["used_percent"],
            3.0
        );
    }
}

#[test]
fn renew_resolves_the_short_name_before_it_starts_the_login() {
    let env = Env::new();
    let output = env.claudectl(&["renew", "amir2", "--no-browser"]);
    let logins = env.logins.lock().unwrap().clone();
    assert_eq!(
        logins.len(),
        1,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(logins[0]["alias"], "amir2@sawmills.ai");
    assert_eq!(logins[0]["renew"], true);
}

#[test]
fn status_resolves_the_short_name_of_a_server_account() {
    let env = Env::new();
    let output = env.claudectl(&["status", "amir2"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout
            .lines()
            .any(|l| l.contains("amir2") && l.contains("ready")),
        "{stdout}"
    );
    let report = env.claudectl(&["status", "amir2", "--json"]);
    let report: Value = serde_json::from_slice(&report.stdout).unwrap();
    let alias = report["server"]["accounts"][0]["alias"].as_str().unwrap();
    assert!(
        stdout
            .lines()
            .any(|line| line.contains(alias) && line.contains("ready")),
        "focused status must show the selectable full alias"
    );
    let command = format!("claudectl run {alias}");
    assert!(
        stdout
            .lines()
            .any(|line| line == format!("Next: {command}"))
    );
    assert_eq!(report["next"].as_str(), Some(command.as_str()));
    // The cached view, from the usage the live read saved, resolves the same name.
    let output = env.claudectl(&["status", "amir2", "--cached"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("amir2"), "{stdout}");
}

#[test]
fn use_server_alias_repoints_plain_claude_without_changing_live_credentials() {
    use claudectl::central::shim::{self, Spec};

    let env = Env::new();
    let home = env.home.path();
    let path = env.claude_path(true);
    let real = home.join("real-bin/claude");
    let shim_dir = home.join(".local/claudectl/bin");
    shim::install(
        &Spec {
            alias: "previous-account".into(),
            real,
            claudectl: assert_cmd::cargo::cargo_bin("claudectl"),
            local: false,
        },
        &shim_dir,
    )
    .unwrap();
    let live = home.join(".claude/.credentials.json");
    private_write(&live, "synthetic-live-login-must-stay");
    let output = env.with_path(&["use", "amir2"], &path);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("amir2@sawmills.ai"));
    let selected = shim::status(&home.join(".local/claudectl/bin"), &path).unwrap();
    assert_eq!(selected.alias.as_deref(), Some("amir2@sawmills.ai"));
    assert!(selected.first_on_path && selected.real_ok && selected.claudectl_ok);
    assert_eq!(
        std::fs::read_to_string(live).unwrap(),
        "synthetic-live-login-must-stay"
    );
}

#[test]
fn automatic_use_installs_a_server_account_and_status_marks_plain_claude() {
    let env = Env::new();
    let path = env.claude_path(true);
    let output = env.with_path(&["use"], &path);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("amir2@sawmills.ai"));
    let paths = claudectl::config::Paths::from_home(env.home.path().into());
    let creds = serde_json::from_value(json!({"claudeAiOauth":{"accessToken":""}})).unwrap();
    claudectl::profile::save_profile_to(&paths, "local", &creds, None).unwrap();
    claudectl::profile::set_active_from(&paths, "local").unwrap();
    let output = env.with_path(&["status"], &path);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("(plain claude)"));
    let output = env.with_path(&["status", "--json"], &path);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["server"]["accounts"][0]["active"], true);
    assert_eq!(report["accounts"][0]["active"], true);
}

#[test]
fn automatic_selection_accepts_an_unopened_five_hour_window() {
    let env = Env::with_usage(Some(json!({
        "data": {"seven_day": {"utilization": 40},
            "extra_usage": {"is_enabled": false}},
        "observed_at": chrono::Utc::now().timestamp_millis(),
        "next_retry_at": 0, "stale": false, "error": null,
    })));
    // `run` and `use` share the server picker. Exercise it in a child CLI with
    // the fixture's loopback opt-in, without acquiring a provider token.
    let output = env.with_path(&["use"], &env.claude_path(true));
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("amir2@sawmills.ai"));
}

#[test]
fn use_prints_one_path_line_without_editing_shell_startup() {
    let env = Env::new();
    let path = env.claude_path(false);
    let startup = env.home.path().join(".zshrc");
    std::fs::write(&startup, "# leave my shell alone\n").unwrap();
    let output = env.with_path(&["use", "amir2"], &path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout)
            .matches("export PATH=")
            .count(),
        1
    );
    assert_eq!(
        std::fs::read_to_string(startup).unwrap(),
        "# leave my shell alone\n"
    );
    let output = env.with_path(&["status", "--json"], &path);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["server"]["accounts"][0]["active"], false);
}

#[test]
fn automatic_use_and_run_refuse_a_99_percent_week_with_the_actual_reason() {
    let env = Env::with_usage(Some(json!({
        "data": {"five_hour": {"utilization": 1}, "seven_day": {"utilization": 99},
            "extra_usage": {"is_enabled": false}},
        "observed_at": chrono::Utc::now().timestamp_millis(),
        "next_retry_at": 0, "stale": false, "error": null,
    })));
    for command in ["use", "run"] {
        let output = env.claudectl(&[command]);
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("weekly headroom"), "{error}");
        assert!(error.contains("Try: claudectl status --details"), "{error}");
    }
    assert!(!env.home.path().join(".local/claudectl/bin/claude").exists());
}

#[test]
fn an_unknown_use_alias_names_the_accounts_and_next_command() {
    let env = Env::new();
    let output = env.claudectl(&["use", "nobody"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(error.contains("no account named 'nobody'"), "{error}");
    assert!(error.contains("amir2@sawmills.ai"), "{error}");
    assert!(error.contains("Try: claudectl status"), "{error}");
}

#[test]
fn use_a_local_profile_restores_local_plain_claude_after_a_server_selection() {
    use claudectl::{api::CredentialsFile, config::Paths, profile};
    let env = Env::new();
    let path = env.claude_path(true);
    assert!(env.with_path(&["use", "amir2"], &path).status.success());
    let paths = Paths::from_home(env.home.path().into());
    let creds: CredentialsFile = serde_json::from_value(json!({
        "claudeAiOauth": {"accessToken": "synthetic-local", "subscriptionType": "max"}
    }))
    .unwrap();
    profile::save_profile_to(&paths, "local", &creds, None).unwrap();
    let output = env.with_path(&["use", "local"], &path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        profile::get_active_from(&paths).unwrap().as_deref(),
        Some("local")
    );
    let live: CredentialsFile =
        serde_json::from_slice(&std::fs::read(paths.claude_credentials_file()).unwrap()).unwrap();
    assert_eq!(live.claude_ai_oauth.access_token, "synthetic-local");
    assert!(
        claudectl::central::shim::status(&paths.home.join(".local/claudectl/bin"), &path)
            .unwrap()
            .local
    );
}

#[test]
fn use_selects_a_displayed_local_name_before_a_server_prefix() {
    use claudectl::{config::Paths, profile};

    let env = Env::new();
    let path = env.claude_path(true);
    let paths = Paths::from_home(env.home.path().into());
    let creds =
        serde_json::from_value(json!({"claudeAiOauth":{"accessToken":"local-fixture"}})).unwrap();
    for alias in ["ami@example.org", "other@example.org"] {
        profile::save_profile_to(&paths, alias, &creds, None).unwrap();
    }
    let output = env.with_path(&["use", "ami"], &path);
    assert!(output.status.success());
    assert_eq!(
        profile::get_active_from(&paths).unwrap().as_deref(),
        Some("ami@example.org")
    );
}

#[test]
fn use_repoints_a_custom_shim_whose_real_claude_is_outside_path() {
    use claudectl::central::shim::{self, Spec};
    let env = Env::new();
    env.claude_path(false);
    let dir = env.home.path().join("custom-shim");
    shim::install(
        &Spec {
            alias: "previous".into(),
            real: env.home.path().join("real-bin/claude"),
            claudectl: assert_cmd::cargo::cargo_bin("claudectl"),
            local: false,
        },
        &dir,
    )
    .unwrap();
    let path = std::env::join_paths([dir.clone(), "/usr/bin".into(), "/bin".into()]).unwrap();
    let output = env.with_path(&["use", "amir2"], &path);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        shim::status(&dir, &path).unwrap().alias.as_deref(),
        Some("amir2@sawmills.ai")
    );
}

#[test]
fn local_use_keeps_a_nonstandard_executable_reachable_and_can_switch_back() {
    use claudectl::{
        central::shim::{self, Spec},
        config::Paths,
        profile,
    };
    let env = Env::new();
    env.claude_path(false);
    let home = env.home.path();
    let real = home.join("real-bin/claude-code");
    std::fs::rename(home.join("real-bin/claude"), &real).unwrap();
    std::fs::write(&real, "#!/bin/sh\nprintf 'synthetic-local-claude\\n'\n").unwrap();
    let paths = Paths::from_home(home.into());
    let creds = serde_json::from_value(json!({"claudeAiOauth": {"accessToken":"synthetic-local"}}))
        .unwrap();
    profile::save_profile_to(&paths, "local", &creds, None).unwrap();
    let dir = home.join(".local/claudectl/bin");
    shim::install(
        &Spec {
            alias: "previous".into(),
            real,
            claudectl: assert_cmd::cargo::cargo_bin("claudectl"),
            local: false,
        },
        &dir,
    )
    .unwrap();
    let path = std::env::join_paths([dir, "/usr/bin".into(), "/bin".into()]).unwrap();
    let output = env.with_path(&["use", "local"], &path);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(!text.contains("export PATH="));
    let found = std::process::Command::new("/bin/sh")
        .env_clear()
        .env("HOME", home)
        .env("PATH", &path)
        .args(["-c", "claude"])
        .output()
        .unwrap();
    assert!(found.status.success());
    assert_eq!(
        String::from_utf8_lossy(&found.stdout).trim(),
        "synthetic-local-claude"
    );
    let output = env.with_path(&["use", "amir2"], &path);
    assert!(output.status.success(), "{output:?}");
    assert!(
        !shim::status(&home.join(".local/claudectl/bin"), &path)
            .unwrap()
            .local
    );
    std::fs::remove_file(home.join("real-bin/claude-code")).unwrap();
    let fallback_path = env.claude_path(true);
    let output = env.with_path(&["use", "local"], &fallback_path);
    assert!(output.status.success(), "{output:?}");
    let selected = shim::status(&home.join(".local/claudectl/bin"), &fallback_path).unwrap();
    assert!(selected.local);
    assert_eq!(
        selected.real.as_deref(),
        Some(home.join("real-bin/claude").as_path())
    );
}

#[test]
fn rm_names_the_resolved_account_before_and_after_it_removes_it() {
    let env = Env::new();
    // A prefix: the confirmation names the account it would remove, never the typed text.
    let output = env.claudectl(&["rm", "am"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("Try: claudectl rm amir2@sawmills.ai --yes"),
        "{stderr}"
    );
    let output = env.claudectl(&["rm", "am", "--yes"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("amir2@sawmills.ai removed"), "{stdout}");
}

#[test]
fn cached_server_status_resolves_the_short_name() {
    let env = Env::new();
    // A live read saves the usage on this machine.
    assert!(
        env.claudectl(&["server", "status", "amir2"])
            .status
            .success()
    );
    let output = env.claudectl(&["server", "status", "amir2", "--cached", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let usage: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(usage["data"]["five_hour"]["utilization"], 3, "{usage}");
}

#![cfg(all(feature = "server", target_os = "linux"))]
//! `claudectl server migrate --all` against a scripted account server. Linux only: the live
//! login is a file there, so no Keychain is touched. Synthetic tokens only.
mod common;

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use claudectl::{
    api::{CredentialsFile, OauthCreds},
    config::Paths,
    profile,
};
use common::Command;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// What the fake server does with an alias's import.
#[derive(Clone, Copy, PartialEq)]
enum Script {
    Ok,
    /// First import refused (409), later ones succeed.
    Flaky,
    Superseded,
    Unrotated,
    Gone,
    /// The import commits but the reply is lost (503).
    Lost,
    /// 503 and nothing committed.
    Down,
    /// 503 after admitting without a verified rotation.
    Pending,
}

#[derive(Default)]
struct Fake {
    scripts: HashMap<String, Script>,
    identities: HashMap<String, String>,
    receipts: HashMap<String, Value>,
    pending: HashSet<String>,
    imports: HashMap<String, usize>,
    imported_refresh: HashMap<String, String>,
    me_down: bool,
    /// The claudectl auth lock, probed while a refresh is in flight.
    lock_path: Option<PathBuf>,
    lock_held_during_refresh: Option<bool>,
    /// A profile file rewritten while the refresh is in flight.
    rewrite: Option<(PathBuf, String)>,
    refreshes: usize,
    /// Receipt lookups answer 200 with a body that is not JSON.
    garbage_receipts: bool,
    cancelled: HashSet<String>,
    /// Account and usage reads answer 503.
    down: bool,
    /// Account reads answer 401 (a revoked machine).
    rejected: bool,
    /// Server accounts the server marks unavailable.
    unavailable: HashSet<String>,
    /// Usage reads served.
    usage_reads: usize,
}
type Shared = Arc<Mutex<Fake>>;

fn error(status: StatusCode, reason: &str) -> Response {
    (status, Json(json!({"error": reason}))).into_response()
}

async fn me(State(fake): State<Shared>) -> Response {
    if fake.lock().unwrap().me_down {
        return error(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    }
    Json(json!({"id":"person","machine":"m"})).into_response()
}
async fn receipt(State(fake): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let fake = fake.lock().unwrap();
    if fake.garbage_receipts {
        return (StatusCode::OK, "not json").into_response();
    }
    let id = &q["migration_id"];
    match fake.receipts.get(id) {
        Some(r) => Json(json!({"receipt": r, "state": "complete"})).into_response(),
        None if fake.pending.contains(id) => {
            Json(json!({"receipt": null, "state": "pending"})).into_response()
        }
        None => Json(json!({"receipt": null, "state": "none"})).into_response(),
    }
}
async fn import(State(fake): State<Shared>, Json(body): Json<Value>) -> Response {
    let mut fake = fake.lock().unwrap();
    let alias = body["alias"].as_str().unwrap().to_string();
    let id = body["migration_id"].as_str().unwrap().to_string();
    let count = {
        let c = fake.imports.entry(id.clone()).or_default();
        *c += 1;
        *c
    };
    fake.imported_refresh.insert(
        alias.clone(),
        body["grant"]["refresh_token"].as_str().unwrap().into(),
    );
    let receipt = json!({
        "account_id": "a".repeat(64),
        "identity": {"account_uuid": fake.identities[&alias], "organization_uuid": "org"},
        "migration_id": id,
    });
    match fake.scripts.get(&alias).copied().unwrap_or(Script::Ok) {
        Script::Flaky if count == 1 => {
            error(StatusCode::CONFLICT, "admission_refused_reconcile_receipt")
        }
        Script::Superseded => error(StatusCode::CONFLICT, "migration_superseded"),
        Script::Unrotated => error(StatusCode::CONFLICT, "refresh_token_not_rotated"),
        Script::Gone => error(StatusCode::GONE, "account_deleted"),
        Script::Down => error(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        Script::Pending => {
            fake.pending.insert(id);
            error(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        }
        Script::Lost => {
            fake.receipts.insert(id, receipt);
            error(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        }
        _ => {
            fake.receipts.insert(id, receipt.clone());
            Json(receipt).into_response()
        }
    }
}
async fn cancel(State(fake): State<Shared>, Json(body): Json<Value>) -> Response {
    let mut fake = fake.lock().unwrap();
    let id = body["migration_id"].as_str().unwrap().to_string();
    if fake.receipts.contains_key(&id) || fake.pending.contains(&id) {
        return error(StatusCode::CONFLICT, "migration_admitted");
    }
    fake.cancelled.insert(id);
    Json(json!({"state":"cancelled"})).into_response()
}
async fn accounts(State(fake): State<Shared>) -> Response {
    let fake = fake.lock().unwrap();
    if fake.down {
        return error(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    }
    if fake.rejected {
        return error(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let mut aliases: Vec<&String> = fake.imported_refresh.keys().collect();
    aliases.sort();
    Json(json!(
        aliases
            .iter()
            .map(|alias| json!({
                "provider": "anthropic",
                "account_id": "a".repeat(64),
                "alias": alias,
                "identity": {"account_uuid": fake.identities[*alias], "organization_uuid": "org"},
                "available": !fake.unavailable.contains(*alias),
            }))
            .collect::<Vec<_>>()
    ))
    .into_response()
}
async fn usage(State(fake): State<Shared>) -> Response {
    {
        let mut fake = fake.lock().unwrap();
        if fake.down {
            return error(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
        }
        fake.usage_reads += 1;
    }
    let now = chrono::Utc::now().timestamp_millis();
    Json(json!({
        "data": {
            "five_hour": {"utilization": 42.0, "resets_at": "2099-01-01T00:00:00Z"},
            "seven_day": {"utilization": 7.0, "resets_at": "2099-01-02T00:00:00Z"},
        },
        "observed_at": now - 60_000,
        "next_retry_at": now + 240_000,
        "stale": false,
        "error": null,
    }))
    .into_response()
}
/// The provider usage endpoint, for local profiles.
async fn provider_usage() -> Json<Value> {
    Json(json!({"five_hour": {"utilization": 11.0, "resets_at": "2099-01-01T00:00:00Z"}}))
}
async fn token(State(fake): State<Shared>) -> Json<Value> {
    let mut fake = fake.lock().unwrap();
    fake.refreshes += 1;
    if let Some(path) = fake.lock_path.clone() {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap();
        fake.lock_held_during_refresh = Some(file.try_lock().is_err());
    }
    if let Some((path, contents)) = fake.rewrite.take() {
        std::fs::write(path, contents).unwrap();
    }
    Json(
        json!({"access_token":"rotated-access","refresh_token":"rotated-refresh","expires_in":3600}),
    )
}

struct Env {
    home: tempfile::TempDir,
    paths: Paths,
    origin: String,
    bin: PathBuf,
    fake: Shared,
    _server: std::thread::JoinHandle<()>,
}

fn creds(token: &str, expires_in_ms: i64) -> CredentialsFile {
    CredentialsFile {
        claude_ai_oauth: OauthCreds {
            access_token: format!("{token}-access"),
            refresh_token: Some(format!("{token}-refresh")),
            expires_at: Some(chrono::Utc::now().timestamp_millis() + expires_in_ms),
            scopes: vec!["user:inference".into(), "user:profile".into()],
            subscription_type: None,
            rate_limit_tier: None,
            extra: Default::default(),
        },
        extra: Default::default(),
    }
}
fn private_write(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

impl Env {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().into());
        let fake: Shared = Arc::default();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/v1/me", get(me))
            .route("/v2/anthropic/migrations", get(receipt).post(import))
            .route("/v2/anthropic/migrations/cancel", post(cancel))
            .route("/token", post(token))
            .route("/v2/anthropic/accounts", get(accounts))
            .route("/v2/anthropic/usage", get(usage))
            .route("/api/oauth/usage", get(provider_usage))
            .with_state(fake.clone());
        let server = std::thread::spawn(move || {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    axum::serve(listener, app).await.unwrap();
                });
        });
        // Connection to the fake server.
        let dir = paths.claudectl_dir().join("server");
        private_write(
            &dir.join("connection.json"),
            &json!({"server":origin,"user_id":"person","token_file":dir.join("machine.json")})
                .to_string(),
        );
        private_write(
            &dir.join("machine.json"),
            &json!("synthetic-machine-token").to_string(),
        );
        // A qualified synthetic Claude build on PATH.
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let claude = bin.join("claude");
        std::fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let env = Self {
            home,
            paths,
            origin,
            bin,
            fake,
            _server: server,
        };
        env.qualify();
        env
    }
    fn qualify(&self) {
        let digest = claudectl::exec::sha256_file(&self.bin.join("claude")).unwrap();
        private_write(
            &self
                .paths
                .claudectl_dir()
                .join("server/qualified-host-config-builds.json"),
            &json!([{"sha256":digest,"platform":std::env::consts::OS,"qualified_at":"2026-10-07T00:00:00Z","check":"supervised_host_config"}])
                .to_string(),
        );
    }
    fn unqualify(&self) {
        std::fs::remove_file(
            self.paths
                .claudectl_dir()
                .join("server/qualified-host-config-builds.json"),
        )
        .unwrap();
    }
    fn profile(&self, alias: &str, uuid: &str, script: Script, expires_in_ms: i64) {
        profile::save_profile_to(
            &self.paths,
            alias,
            &creds(alias, expires_in_ms),
            Some(json!({"accountUuid":uuid,"organizationUuid":"org"})),
        )
        .unwrap();
        let mut fake = self.fake.lock().unwrap();
        fake.scripts.insert(alias.into(), script);
        fake.identities.insert(alias.into(), uuid.into());
    }
    /// The host's live login for `alias` (Linux: the credentials file and ~/.claude.json).
    fn live(&self, alias: &str, uuid: &str, token: &str) {
        self.profile(alias, uuid, Script::Ok, 3_600_000);
        private_write(
            &self.paths.claude_credentials_file(),
            &serde_json::to_string(&creds(token, 3_600_000)).unwrap(),
        );
        std::fs::write(
            self.paths.claude_json(),
            json!({"oauthAccount":{"accountUuid":uuid,"organizationUuid":"org"}}).to_string(),
        )
        .unwrap();
        profile::set_active_from(&self.paths, alias).unwrap();
    }
    fn script(&self, alias: &str, script: Script) {
        self.fake
            .lock()
            .unwrap()
            .scripts
            .insert(alias.into(), script);
    }
    fn run(&self, args: &[&str], pids: &str) -> (bool, String) {
        self.run_with(args, pids, &[])
    }
    fn run_with(&self, args: &[&str], pids: &str, env: &[(&str, &Path)]) -> (bool, String) {
        let mut path = self.bin.as_os_str().to_owned();
        path.push(":");
        path.push(common::path());
        let output = Command::cargo_bin("claudectl")
            .unwrap()
            .envs(env.iter().map(|(k, v)| (*k, *v)))
            .env("HOME", self.home.path())
            .env("PATH", path)
            .env("CLAUDECTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env("CLAUDECTL_TEST_CLAUDE_PIDS", pids)
            .env("CLAUDECTL_TEST_TOKEN_URL", format!("{}/token", self.origin))
            .args(["server", "migrate"])
            .args(args)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), text)
    }
    /// Any claudectl command in this environment.
    fn cli(&self, args: &[&str]) -> (bool, String) {
        let output = Command::cargo_bin("claudectl")
            .unwrap()
            .env("HOME", self.home.path())
            .env("CLAUDECTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env("CLAUDECTL_TEST_TOKEN_URL", format!("{}/token", self.origin))
            .env(
                "CLAUDECTL_TEST_USAGE_URL",
                format!("{}/api/oauth/usage", self.origin),
            )
            .args(args)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), text)
    }
    fn all(&self) -> (bool, String) {
        self.run(&["--all", "--exclusive-owner"], "")
    }
    fn row(text: &str, alias: &str) -> String {
        text.lines()
            .find(|l| l.split_whitespace().next() == Some(alias))
            .unwrap_or_else(|| panic!("no row for {alias} in:\n{text}"))
            .to_string()
    }
    fn has_credentials(&self, alias: &str) -> bool {
        self.paths
            .profiles_dir()
            .join(alias)
            .join("credentials.json")
            .exists()
    }
    fn fenced(&self, alias: &str) -> bool {
        use sha2::{Digest, Sha256};
        let hash = format!(
            "{:x}",
            Sha256::digest(alias.to_ascii_lowercase().as_bytes())
        );
        self.paths
            .claudectl_dir()
            .join("server/migrations")
            .join(hash)
            .join("journal.json")
            .exists()
    }
    fn imports(&self) -> usize {
        self.fake.lock().unwrap().imports.values().sum()
    }
}

#[test]
fn all_saved_accounts_migrate_and_a_rerun_reports_already() {
    let env = Env::new();
    for (alias, uuid) in [
        ("a1", "u-a1-0000"),
        ("b2", "u-b2-0000"),
        ("c3", "u-c3-0000"),
    ] {
        env.profile(alias, uuid, Script::Ok, 3_600_000);
    }
    let (ok, text) = env.all();
    assert!(ok, "{text}");
    for alias in ["a1", "b2", "c3"] {
        assert!(Env::row(&text, alias).contains("migrated"), "{text}");
        assert!(!env.has_credentials(alias));
        assert!(env.fenced(alias));
    }
    let (ok, text) = env.all();
    assert!(ok, "{text}");
    for alias in ["a1", "b2", "c3"] {
        assert!(Env::row(&text, alias).contains("already"), "{text}");
    }
    assert_eq!(env.imports(), 3, "a rerun must not import again");
}

#[test]
fn status_is_one_table_of_local_and_server_accounts() {
    let env = Env::new();
    for (alias, uuid) in [("a1", "u-a1-0000"), ("b2", "u-b2-0000")] {
        env.profile(alias, uuid, Script::Ok, 3_600_000);
    }
    let (ok, text) = env.all();
    assert!(ok, "{text}");
    // A local profile that stays local.
    env.profile("loc", "u-loc-000", Script::Ok, 3_600_000);
    let report = |text: &str| -> Value {
        let json = &text[text.find('{').unwrap()..=text.rfind('}').unwrap()];
        serde_json::from_str(json).unwrap_or_else(|_| panic!("{text}"))
    };

    // --json: `accounts` keeps its v1 shape; server accounts come in the additive `server` key.
    let (ok, text) = env.cli(&["status", "--json", "--cached"]);
    assert!(ok, "{text}");
    let doc = report(&text);
    assert_eq!(doc["version"], 1, "{text}");
    let local = doc["accounts"].as_array().unwrap();
    assert_eq!(local.len(), 3, "{text}");
    for account in local {
        let keys: HashSet<&str> = account
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        // Version 1 keeps every key; SAW-12696 added state, billed, fresh and on_server.
        let v1 = HashSet::from([
            "alias",
            "label",
            "active",
            "plan",
            "billing_class",
            "exhausted",
            "windows",
            "extra_usage",
            "token_expires_in_seconds",
            "usage_age_seconds",
            "usage_stale",
            "error",
        ]);
        assert!(keys.is_superset(&v1), "{text}");
        assert_eq!(
            keys.difference(&v1).copied().collect::<HashSet<_>>(),
            HashSet::from([
                "state",
                "billed",
                "fresh",
                "on_server",
                "limit_reset_offers",
                "pace_points",
            ]),
            "{text}"
        );
        assert!(account["pace_points"].is_null() || account["pace_points"].is_number());
        if account["alias"] != "loc" {
            assert_eq!(account["error"], "migrated to the account server", "{text}");
        }
    }

    let (ok, text) = env.cli(&["status", "--json"]);
    assert!(ok, "{text}");
    let doc = report(&text);
    assert_eq!(doc["server"]["state"], "connected", "{text}");
    let remote = doc["server"]["accounts"].as_array().unwrap();
    assert_eq!(remote.len(), 2, "{text}");
    for account in remote {
        assert_eq!(account["available"], true, "{text}");
        assert_eq!(account["error"], Value::Null, "{text}");
        assert_eq!(
            account["windows"]["five_hour"]["used_percent"], 42.0,
            "{text}"
        );
        assert_eq!(
            account["windows"]["seven_day"]["used_percent"], 7.0,
            "{text}"
        );
        assert_eq!(account["usage_stale"], false, "{text}");
    }

    // The default output is a table, never JSON: local and server rows together.
    let (ok, text) = env.cli(&["status"]);
    assert!(ok, "{text}");
    assert!(!text.trim_start().starts_with('{'), "{text}");
    // The compact view (SAW-12677): one line per account and one Next line.
    for word in ["State", "loc", "a1", "b2", "42", "Next: claudectl"] {
        assert!(text.contains(word), "{word} missing:\n{text}");
    }
    assert!(!text.contains("Cannot read saved login"), "{text}");
    assert_eq!(
        text.lines()
            .filter(|l| !l.starts_with("Next:") && l.split_whitespace().any(|w| w == "a1"))
            .count(),
        1,
        "a migrated alias shows once:\n{text}"
    );

    // One account asks the server about that account only.
    let before = env.fake.lock().unwrap().usage_reads;
    let (ok, text) = env.cli(&["status", "a1", "--json"]);
    assert!(ok, "{text}");
    assert_eq!(env.fake.lock().unwrap().usage_reads - before, 1, "{text}");
    assert_eq!(
        report(&text)["server"]["accounts"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "{text}"
    );

    // A server-only account (signed in on the server) and an unavailable one, saved by a
    // normal run, still show offline with --cached.
    {
        let mut fake = env.fake.lock().unwrap();
        fake.identities.insert("srv".into(), "u-srv-000".into());
        fake.imported_refresh
            .insert("srv".into(), "server-login".into());
        fake.unavailable.insert("b2".into());
    }
    let (ok, text) = env.cli(&["status", "--json"]);
    assert!(ok, "{text}");
    let (ok, text) = env.cli(&["status", "--json", "--cached"]);
    assert!(ok, "{text}");
    let doc = report(&text);
    let remote = doc["server"]["accounts"].as_array().unwrap();
    let find = |alias: &str| {
        remote
            .iter()
            .find(|a| a["alias"] == alias)
            .unwrap_or_else(|| panic!("{alias} missing: {text}"))
    };
    assert_eq!(find("srv")["available"], true, "{text}");
    assert_eq!(find("b2")["available"], false, "{text}");
    assert_eq!(find("a1")["available"], true, "{text}");
    let (ok, text) = env.cli(&["status", "--cached"]);
    assert!(ok, "{text}");
    assert!(text.contains("srv"), "{text}");

    // Server down: local rows still print, server rows say so, exit 0.
    env.fake.lock().unwrap().down = true;
    let (ok, text) = env.cli(&["status"]);
    assert!(ok, "{text}");
    assert!(text.contains("loc"), "{text}");
    assert!(text.contains("server unreachable"), "{text}");
    assert!(!text.contains("Cannot read saved login"), "{text}");
    let (ok, text) = env.cli(&["status", "--json"]);
    assert!(ok, "{text}");
    let doc = report(&text);
    assert_eq!(doc["server"]["state"], "unreachable", "{text}");
    assert_eq!(doc["accounts"].as_array().unwrap().len(), 3, "{text}");
    // Every server account this machine read before stays listed, server-only ones too.
    let remote: Vec<&str> = doc["server"]["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["alias"].as_str().unwrap())
        .collect();
    assert_eq!(remote, ["a1", "b2", "srv"], "{text}");
    for account in doc["server"]["accounts"].as_array().unwrap() {
        assert_eq!(account["available"], false, "{text}");
        assert!(
            account["error"].as_str().unwrap().contains("unreachable"),
            "{text}"
        );
    }
    let (_, text) = env.cli(&["status"]);
    assert!(
        text.lines()
            .any(|l| l.split_whitespace().next() == Some("srv")),
        "{text}"
    );
}

#[test]
fn status_handles_pending_removed_unknown_and_refused_accounts() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, 3_600_000);
    env.profile("b2", "u-b2-0000", Script::Ok, 3_600_000);
    // b2's import commits but the reply is lost: a fence without a receipt.
    env.script("b2", Script::Lost);
    let (_, text) = env.all();
    assert!(Env::row(&text, "b2").contains("lost-reply"), "{text}");
    let report = |text: &str| -> Value {
        let json = &text[text.find('{').unwrap()..=text.rfind('}').unwrap()];
        serde_json::from_str(json).unwrap_or_else(|_| panic!("{text}"))
    };
    let local = |doc: &Value, alias: &str| -> Value {
        doc["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["alias"] == alias)
            .unwrap_or_else(|| panic!("{alias} missing: {doc}"))
            .clone()
    };
    // A pending fence is not a local account: no credential read, a clear next step.
    let (ok, text) = env.cli(&["status", "--json", "--cached"]);
    assert!(ok, "{text}");
    assert_eq!(
        local(&report(&text), "b2")["error"],
        "server migration pending",
        "{text}"
    );
    let (_, text) = env.cli(&["status", "--cached"]);
    assert!(text.contains("migration pending"), "{text}");

    // An alias removed from the server is not "on server".
    env.fake.lock().unwrap().imported_refresh.remove("a1");
    let (ok, text) = env.cli(&["status"]);
    assert!(ok, "{text}");
    let row = text
        .lines()
        .find(|l| l.split_whitespace().any(|w| w == "a1"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(row.contains("not on server"), "{text}");
    assert!(!row.starts_with('→'), "never the account to use:\n{text}");

    // A typo is not an available server account, even offline.
    let (ok, text) = env.cli(&["status", "nosuch", "--cached", "--json"]);
    assert!(!ok, "{text}");

    // A machine the server refuses is told so, not "unreachable".
    env.fake.lock().unwrap().rejected = true;
    let (ok, text) = env.cli(&["status", "--json"]);
    assert!(ok, "{text}");
    assert_eq!(report(&text)["server"]["state"], "rejected", "{text}");
    let (_, text) = env.cli(&["status"]);
    assert!(text.contains("server refused"), "{text}");
    assert!(!text.contains("server unreachable"), "{text}");
}

#[test]
fn status_shows_a_migrated_live_login_once_as_a_server_row() {
    let env = Env::new();
    env.live("me", "u-me-0000", "live");
    let (ok, text) = env.all();
    assert!(ok, "{text}");
    // The live login still holds the retired grant until the user logs out.
    assert!(env.paths.claude_credentials_file().exists());
    let (ok, text) = env.cli(&["status", "--json"]);
    assert!(ok, "{text}");
    let json = &text[text.find('{').unwrap()..=text.rfind('}').unwrap()];
    let doc: Value = serde_json::from_str(json).unwrap();
    assert_eq!(
        doc["accounts"][0]["error"], "migrated to the account server",
        "{text}"
    );
    assert_eq!(doc["server"]["accounts"][0]["alias"], "me", "{text}");
    let (ok, text) = env.cli(&["status"]);
    assert!(ok, "{text}");
    assert_eq!(
        text.lines()
            .filter(|l| !l.starts_with("Next:") && l.split_whitespace().any(|w| w == "me"))
            .count(),
        1,
        "{text}"
    );
    assert!(
        text.contains("Next: claudectl run"),
        "a server account is the one to run:\n{text}"
    );
}

#[test]
fn server_status_and_accounts_print_tables_unless_json_is_asked() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, 3_600_000);
    let (ok, text) = env.all();
    assert!(ok, "{text}");
    let (ok, text) = env.cli(&["server", "accounts"]);
    assert!(ok, "{text}");
    assert!(!text.trim_start().starts_with('['), "{text}");
    assert!(text.contains("a1") && text.contains("Account"), "{text}");
    let (ok, text) = env.cli(&["server", "accounts", "--json"]);
    assert!(ok, "{text}");
    let accounts: Value = serde_json::from_str(text.trim()).unwrap_or_else(|_| panic!("{text}"));
    assert_eq!(accounts[0]["alias"], "a1", "{text}");

    let (ok, text) = env.cli(&["server", "status", "a1"]);
    assert!(ok, "{text}");
    assert!(!text.trim_start().starts_with('{'), "{text}");
    assert!(text.contains("42") && text.contains("5h"), "{text}");
    let (ok, text) = env.cli(&["server", "status", "a1", "--json"]);
    assert!(ok, "{text}");
    let usage: Value = serde_json::from_str(text.trim()).unwrap_or_else(|_| panic!("{text}"));
    assert_eq!(usage["data"]["five_hour"]["utilization"], 42.0, "{text}");
}

#[test]
fn one_account_failing_mid_run_stays_fenced_and_a_rerun_completes_it() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, 3_600_000);
    env.profile("b2", "u-b2-0000", Script::Flaky, 3_600_000);
    env.profile("c3", "u-c3-0000", Script::Ok, 3_600_000);
    let (ok, text) = env.all();
    assert!(!ok, "{text}");
    assert!(Env::row(&text, "a1").contains("migrated"), "{text}");
    assert!(Env::row(&text, "b2").contains("failed:fenced"), "{text}");
    assert!(Env::row(&text, "c3").contains("migrated"), "{text}");
    assert!(env.fenced("b2"));
    let (ok, text) = env.all();
    assert!(ok, "{text}");
    assert!(Env::row(&text, "b2").contains("migrated"), "{text}");
}

#[test]
fn a_lost_reply_halts_the_run_and_a_rerun_finds_the_receipt_without_a_second_import() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Lost, 3_600_000);
    env.profile("b2", "u-b2-0000", Script::Ok, 3_600_000);
    let (ok, text) = env.all();
    assert!(!ok, "{text}");
    assert!(Env::row(&text, "a1").contains("lost-reply"), "{text}");
    assert!(Env::row(&text, "b2").contains("not-attempted"), "{text}");
    assert!(!env.fenced("b2"), "no fence after the server went down");
    let (ok, text) = env.all();
    assert!(ok, "{text}");
    assert!(Env::row(&text, "a1").contains("migrated"), "{text}");
    assert!(Env::row(&text, "b2").contains("migrated"), "{text}");
    assert_eq!(
        env.imports(),
        2,
        "the lost import was found by receipt lookup"
    );
}

#[test]
fn an_unreachable_server_fences_nothing() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, 3_600_000);
    env.fake.lock().unwrap().me_down = true;
    let (ok, text) = env.all();
    assert!(!ok, "{text}");
    assert!(text.contains("nothing was fenced"), "{text}");
    assert!(!env.fenced("a1"));
    assert!(env.has_credentials("a1"));
    // A 5xx mid-run stops the loop: the next account is not fenced.
    env.fake.lock().unwrap().me_down = false;
    env.script("a1", Script::Down);
    env.profile("b2", "u-b2-0000", Script::Ok, 3_600_000);
    let (ok, text) = env.all();
    assert!(!ok, "{text}");
    assert!(Env::row(&text, "b2").contains("not-attempted"), "{text}");
    assert!(!env.fenced("b2"));
}

#[test]
fn superseded_unrotated_and_gone_accounts_get_their_own_rows() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Superseded, 3_600_000);
    env.profile("b2", "u-b2-0000", Script::Unrotated, 3_600_000);
    env.profile("c3", "u-c3-0000", Script::Gone, 3_600_000);
    env.profile("d4", "u-d4-0000", Script::Ok, 3_600_000);
    let (ok, text) = env.all();
    assert!(!ok, "{text}");
    assert!(Env::row(&text, "a1").contains("superseded"), "{text}");
    assert!(Env::row(&text, "a1").contains("--abort a1"), "{text}");
    assert!(Env::row(&text, "b2").contains("unrotated"), "{text}");
    assert!(Env::row(&text, "c3").contains("gone"), "{text}");
    assert!(Env::row(&text, "d4").contains("migrated"), "{text}");
}

#[test]
fn abort_restores_only_when_the_server_never_admitted() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Down, 3_600_000);
    let (_, text) = env.all();
    assert!(env.fenced("a1"), "{text}");
    assert!(!env.has_credentials("a1"));
    let (ok, text) = env.run(&["--abort", "a1"], "");
    assert!(ok, "{text}");
    assert!(!env.fenced("a1"));
    assert!(env.has_credentials("a1"), "the grant is restored");
    assert_eq!(
        env.fake.lock().unwrap().cancelled.len(),
        1,
        "the server confirmed a cancel before the restore"
    );

    env.profile("b2", "u-b2-0000", Script::Pending, 3_600_000);
    env.script("a1", Script::Ok);
    let (_, text) = env.all();
    assert!(env.fenced("b2"), "{text}");
    let (ok, text) = env.run(&["--abort", "b2"], "");
    assert!(!ok, "{text}");
    assert!(text.contains("pending"), "{text}");
    assert!(env.fenced("b2"));
    assert!(!env.has_credentials("b2"));
}

#[test]
fn the_live_login_migrates_last_and_is_never_deleted_automatically() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, 3_600_000);
    env.live("me", "u-me-0000", "live");
    // Without --exclusive-owner nothing migrates, the live login included.
    let (ok, text) = env.run(&["--all"], "");
    assert!(!ok, "{text}");
    assert!(text.contains("--exclusive-owner"), "{text}");
    assert!(!env.fenced("a1") && !env.fenced("me"));
    assert!(env.paths.claude_credentials_file().exists());

    // The import commits but the reply is lost; then Claude rotates the live login.
    env.script("me", Script::Lost);
    let (ok, text) = env.run(&["--all", "--exclusive-owner"], "");
    assert!(!ok, "{text}");
    assert!(Env::row(&text, "me").contains("lost-reply"), "{text}");
    assert_eq!(
        env.fake.lock().unwrap().imported_refresh["me"],
        "live-refresh",
        "the live Keychain grant was migrated, not the profile copy"
    );
    private_write(
        &env.paths.claude_credentials_file(),
        &serde_json::to_string(&creds("changed", 3_600_000)).unwrap(),
    );
    // The receipt is found: migrated. The changed live login is reported, never touched.
    let (ok, text) = env.run(&["--all", "--exclusive-owner"], "");
    assert!(ok, "{text}");
    let row = Env::row(&text, "me");
    assert!(row.contains("migrated"), "{text}");
    assert!(row.contains("live login changed"), "{text}");
    let kept: CredentialsFile =
        serde_json::from_slice(&std::fs::read(env.paths.claude_credentials_file()).unwrap())
            .unwrap();
    assert_eq!(
        kept.claude_ai_oauth.access_token, "changed-access",
        "nothing deleted"
    );

    // Back to the migrated grant: the migration completes, and the live login is never
    // deleted automatically (HQ decision): the user is told to log it out.
    private_write(
        &env.paths.claude_credentials_file(),
        &serde_json::to_string(&creds("live", 3_600_000)).unwrap(),
    );
    let (ok, text) = env.run(&["--all", "--exclusive-owner"], "");
    assert!(ok, "{text}");
    assert!(Env::row(&text, "me").contains("already"), "{text}");
    assert!(
        Env::row(&text, "me").contains("log out the live login"),
        "{text}"
    );
    assert!(text.contains("claude auth logout"), "{text}");
    assert!(
        env.paths.claude_credentials_file().exists(),
        "nothing deleted"
    );
    assert_eq!(
        profile::get_active_from(&env.paths).unwrap().as_deref(),
        Some("me")
    );
    assert!(!env.has_credentials("me"));
}

#[test]
fn a_running_claude_refuses_the_whole_run_even_with_exclusive_owner() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, 3_600_000);
    let (ok, text) = env.run(&["--all", "--exclusive-owner"], "4242");
    assert!(!ok, "{text}");
    assert!(text.contains("4242"), "{text}");
    assert!(!env.fenced("a1"));
    assert_eq!(env.imports(), 0);
}

#[test]
fn an_unqualified_claude_build_fences_nothing() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, 3_600_000);
    env.unqualify();
    let (ok, text) = env.all();
    assert!(!ok, "{text}");
    assert!(text.contains("not qualified"), "{text}");
    assert!(!env.fenced("a1"));
}

#[test]
fn an_expired_inactive_profile_is_refreshed_before_its_fence() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, -1_000);
    let (ok, text) = env.all();
    assert!(ok, "{text}");
    assert_eq!(
        env.fake.lock().unwrap().imported_refresh["a1"],
        "rotated-refresh",
        "the rotated grant was migrated"
    );
    assert!(
        !env.paths
            .claudectl_dir()
            .join("server/refresh-recovery/a1.json")
            .exists(),
        "a saved refresh keeps no recovery copy"
    );
}

#[test]
fn abort_of_a_live_migration_restores_the_profile_and_never_the_live_login() {
    let env = Env::new();
    env.live("me", "u-me-0000", "live");
    env.script("me", Script::Down);
    let (_, text) = env.run(&["--all", "--exclusive-owner"], "");
    assert!(env.fenced("me"), "{text}");
    // The live login is lost meanwhile (for example a logout); abort does not recreate it.
    std::fs::remove_file(env.paths.claude_credentials_file()).unwrap();
    let (ok, text) = env.run(&["--abort", "me"], "");
    assert!(ok, "{text}");
    assert!(text.contains("claudectl use me"), "{text}");
    assert!(
        !env.paths.claude_credentials_file().exists(),
        "abort wrote the live login"
    );
    let restored = profile::get_profile_from(&env.paths, "me")
        .unwrap()
        .read_credentials()
        .unwrap();
    // The profile gets the fenced live grant, the newest copy of the account.
    assert_eq!(
        restored.claude_ai_oauth.refresh_token.as_deref(),
        Some("live-refresh")
    );
    assert!(!env.fenced("me"));
}

#[test]
fn a_fenced_profile_cannot_be_removed_and_abort_still_restores_it() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Down, 3_600_000);
    let (_, text) = env.all();
    assert!(env.fenced("a1"), "{text}");
    let removed = Command::cargo_bin("claudectl")
        .unwrap()
        .env("HOME", env.home.path())
        .args(["remove", "a1"])
        .output()
        .unwrap();
    assert!(!removed.status.success());
    assert!(
        String::from_utf8_lossy(&removed.stderr).contains("--abort"),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert!(env.paths.profiles_dir().join("a1").exists());
    let (ok, text) = env.run(&["--abort", "a1"], "");
    assert!(ok, "{text}");
    assert!(env.has_credentials("a1"));
}

#[test]
fn abort_leaves_a_login_made_after_the_fence_untouched() {
    let env = Env::new();
    env.live("me", "u-me-0000", "live");
    env.script("me", Script::Down);
    let (_, text) = env.run(&["--all", "--exclusive-owner"], "");
    assert!(env.fenced("me"), "{text}");
    // Another login lands while the fence holds.
    let newer = serde_json::to_string(&creds("newer", 3_600_000)).unwrap();
    private_write(&env.paths.claude_credentials_file(), &newer);
    let (ok, text) = env.run(&["--abort", "me"], "");
    assert!(ok, "{text}");
    assert_eq!(
        std::fs::read_to_string(env.paths.claude_credentials_file()).unwrap(),
        newer
    );
    assert!(env.has_credentials("me"));
    assert!(!env.fenced("me"));
}

#[test]
fn a_profile_refresh_holds_no_lock_during_the_network_call() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, -1_000);
    env.fake.lock().unwrap().lock_path = Some(env.paths.claudectl_dir().join("auth-state.lock"));
    let (ok, text) = env.all();
    assert!(ok, "{text}");
    assert_eq!(
        env.fake.lock().unwrap().lock_held_during_refresh,
        Some(false),
        "auth-state.lock was held during the provider call"
    );
}

#[test]
fn a_profile_changed_during_its_refresh_is_not_overwritten() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, -1_000);
    let file = env.paths.profiles_dir().join("a1").join("credentials.json");
    let other = serde_json::to_string(&creds("relogin", 3_600_000)).unwrap();
    env.fake.lock().unwrap().rewrite = Some((file.clone(), other));
    let (ok, text) = env.all();
    assert!(!ok, "{text}");
    assert!(Env::row(&text, "a1").contains("refused"), "{text}");
    let kept: CredentialsFile = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(kept.claude_ai_oauth.access_token, "relogin-access");
    assert!(!env.fenced("a1"));
    // The provider rotated the old grant: its successor must stay recoverable.
    let recovery = env
        .paths
        .claudectl_dir()
        .join("server/refresh-recovery/a1.json");
    let saved: CredentialsFile =
        serde_json::from_slice(&std::fs::read(&recovery).unwrap()).unwrap();
    assert_eq!(
        saved.claude_ai_oauth.refresh_token.as_deref(),
        Some("rotated-refresh")
    );
}

#[test]
fn migrate_all_without_the_exclusive_owner_statement_fences_nothing() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, 3_600_000);
    let (ok, text) = env.run(&["--all"], "");
    assert!(!ok, "{text}");
    assert!(text.contains("--exclusive-owner"), "{text}");
    assert!(!env.fenced("a1"));
    assert!(env.has_credentials("a1"));
    assert_eq!(env.imports(), 0);
}

#[test]
fn a_stale_live_credentials_file_refuses_only_the_live_account_and_fences_nothing() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, 3_600_000);
    env.live("me", "u-me-0000", "stale");
    // macOS: Claude Code refreshed only the Keychain; the file still holds the older grant.
    let keychain = env.home.path().join("keychain-grant.json");
    private_write(
        &keychain,
        &serde_json::to_string(&creds("newer", 3_600_000)).unwrap(),
    );
    let (ok, text) = env.run_with(
        &["--all", "--exclusive-owner"],
        "",
        &[("CLAUDECTL_TEST_KEYCHAIN_GRANT", keychain.as_path())],
    );
    assert!(!ok, "{text}");
    let row = Env::row(&text, "me");
    assert!(row.contains("nothing was fenced"), "{text}");
    assert!(row.contains("claudectl use me"), "{text}");
    assert!(!env.fenced("me"));
    assert!(env.paths.claude_credentials_file().exists());
    assert!(Env::row(&text, "a1").contains("migrated"), "{text}");
}

#[test]
fn abort_refuses_a_fence_of_another_server_or_user() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Down, 3_600_000);
    let (_, text) = env.all();
    assert!(env.fenced("a1"), "{text}");
    // The machine is now connected as another company user; that server knows no admission.
    let dir = env.paths.claudectl_dir().join("server");
    private_write(
        &dir.join("connection.json"),
        &json!({"server":env.origin,"user_id":"someone-else","token_file":dir.join("machine.json")})
            .to_string(),
    );
    let (ok, text) = env.run(&["--abort", "a1"], "");
    assert!(!ok, "{text}");
    assert!(text.contains("another server or user"), "{text}");
    assert!(env.fenced("a1"));
    assert!(!env.has_credentials("a1"));
}

#[test]
fn an_unreadable_sibling_with_the_same_grant_blocks_the_refresh() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, -1_000);
    env.profile("b2", "u-b2-0000", Script::Ok, 3_600_000);
    // b2 cannot be read, so nobody can tell whether it shares a1's grant.
    let b2 = env.paths.profiles_dir().join("b2").join("credentials.json");
    std::fs::write(&b2, "not json").unwrap();
    let (ok, text) = env.all();
    assert!(!ok, "{text}");
    assert!(Env::row(&text, "a1").contains("refused"), "{text}");
    assert_eq!(
        env.fake.lock().unwrap().refreshes,
        0,
        "the grant was rotated"
    );
    assert!(!env.fenced("a1"));
}

#[test]
fn an_active_profile_with_the_same_grant_blocks_the_refresh() {
    let env = Env::new();
    // b2 is the selected profile; the live login has since moved to a newer grant.
    env.live("b2", "u-b2-0000", "b2-live-newer");
    env.profile("a1", "u-a1-0000", Script::Ok, -1_000);
    // a1's saved copy holds b2's saved grant: rotating it would strand b2.
    private_write(
        &env.paths.profiles_dir().join("a1").join("credentials.json"),
        &serde_json::to_string(&creds("b2", -1_000)).unwrap(),
    );
    let (ok, text) = env.all();
    assert!(!ok, "{text}");
    assert!(Env::row(&text, "a1").contains("refused"), "{text}");
    assert_eq!(
        env.fake.lock().unwrap().refreshes,
        0,
        "the grant was rotated"
    );
    assert!(!env.fenced("a1"));
}

#[test]
fn a_malformed_receipt_reply_halts_the_run() {
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, 3_600_000);
    env.profile("b2", "u-b2-0000", Script::Ok, 3_600_000);
    env.fake.lock().unwrap().garbage_receipts = true;
    let (ok, text) = env.all();
    assert!(!ok, "{text}");
    assert!(Env::row(&text, "b2").contains("not-attempted"), "{text}");
    assert!(!env.fenced("b2"));
}

#[test]
fn a_refreshed_grant_that_cannot_be_saved_is_kept_in_a_private_recovery_file() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    env.profile("a1", "u-a1-0000", Script::Ok, -1_000);
    let dir = env.paths.profiles_dir().join("a1");
    let file = dir.join("credentials.json");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let (ok, text) = env.all();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!ok, "{text}");
    assert!(Env::row(&text, "a1").contains("refused"), "{text}");
    assert_eq!(env.fake.lock().unwrap().refreshes, 1);
    let kept = env
        .paths
        .claudectl_dir()
        .join("server/refresh-recovery/a1.json");
    let saved: CredentialsFile = serde_json::from_slice(&std::fs::read(&kept).unwrap()).unwrap();
    assert_eq!(
        saved.claude_ai_oauth.refresh_token.as_deref(),
        Some("rotated-refresh")
    );
    assert_eq!(
        std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!env.fenced("a1"));
}

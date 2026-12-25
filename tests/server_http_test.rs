#![cfg(feature = "server")]
//! The account server's HTTP contract, with a synthetic Anthropic API. No real credential.
mod common;

use axum::{
    Json, Router,
    routing::{get, post},
};
use claudectl::server::{app, engine::Endpoints};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

const AMIR: &str = "amir@sawmills.ai";

async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (origin, task)
}

/// Changes the synthetic Anthropic API while a test runs.
struct Synthetic {
    identity_down: AtomicBool,
    token_seconds: AtomicI64,
    refresh_started: Notify,
}
impl Default for Synthetic {
    fn default() -> Self {
        Self {
            identity_down: AtomicBool::new(false),
            token_seconds: AtomicI64::new(3600),
            refresh_started: Notify::new(),
        }
    }
}

/// A synthetic Anthropic API. Each refresh waits for `release` when one is given.
async fn provider(
    release: Option<Arc<Notify>>,
    synthetic: Arc<Synthetic>,
) -> (Endpoints, tokio::task::JoinHandle<()>) {
    let profile = synthetic.clone();
    let app = Router::new()
        .route(
            "/api/oauth/profile",
            get(move |headers: axum::http::HeaderMap| async move {
                if profile.identity_down.load(Ordering::SeqCst) {
                    return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
                }
                let (uuid, org) = match headers.get("authorization").and_then(|v| v.to_str().ok()) {
                    Some("Bearer second" | "Bearer second-successor") => ("b", "o"),
                    Some("Bearer third") => ("c", "o"),
                    Some("Bearer external") => ("d", "another-org"),
                    _ => ("a", "o"),
                };
                Ok(Json(json!({"account":{"uuid":uuid},"organization":{"uuid":org}})))
            }),
        )
        .route(
            "/token",
            post(move |Json(body): Json<Value>| {
                // Refresh must preserve the linked borrower's provider identity.
                let access = match body["refresh_token"].as_str() {
                    Some("second-refresh" | "second-successor-refresh") => "second-successor",
                    _ => "successor",
                };
                let release = release.clone();
                synthetic.refresh_started.notify_one();
                let expires_in = synthetic.token_seconds.load(Ordering::SeqCst);
                async move {
                    if let Some(release) = release {
                        release.notified().await;
                    }
                    Json(json!({"access_token":access,"refresh_token":format!("{access}-refresh"),"expires_in":expires_in,"scope":"user:inference user:profile"}))
                }
            }),
        );
    let (origin, task) = serve(app).await;
    (
        Endpoints {
            api: origin.clone(),
            token: format!("{origin}/token"),
        },
        task,
    )
}

struct Fixture {
    _root: tempfile::TempDir,
    state: PathBuf,
    database_url: Option<String>,
    server: Arc<app::Server>,
    synthetic: Arc<Synthetic>,
    origin: String,
    http: reqwest::Client,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}
impl Fixture {
    async fn register(&self, email: &str, name: &str) -> (String, String) {
        app::register(self.server.store(), email, name)
            .await
            .unwrap()
    }
    fn file_store(&self) -> bool {
        matches!(
            self.server.store(),
            claudectl::server::store::Store::File(_)
        )
    }
    async fn new(release: Option<Arc<Notify>>) -> Self {
        Self::with_metrics_token(release, None).await
    }
    async fn with_metrics_token(
        release: Option<Arc<Notify>>,
        metrics_token_hash: Option<String>,
    ) -> Self {
        Self::with_users(release, metrics_token_hash, vec![AMIR.into()]).await
    }
    async fn with_users(
        release: Option<Arc<Notify>>,
        metrics_token_hash: Option<String>,
        allowed_users: Vec<String>,
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let key = root.path().join("key");
        app::setup(&state, &key).unwrap();
        let database_url = claudectl::server::testing::fresh_database().await.unwrap();
        let store = match database_url.clone() {
            Some(url) => app::StoreConfig::Postgres(url),
            None => app::StoreConfig::File(state.clone()),
        };
        let synthetic = Arc::new(Synthetic::default());
        let (endpoints, provider) = provider(release, synthetic.clone()).await;
        let server = app::Server::open(app::Config {
            store,
            key,
            allowed_users,
            sso: None,
            metrics_token_hash,
            endpoints,
        })
        .await
        .unwrap();
        let (origin, task) = serve(app::router(server.clone())).await;
        Self {
            _root: root,
            state,
            database_url,
            server,
            synthetic,
            origin,
            http: reqwest::Client::new(),
            tasks: vec![provider, task],
        }
    }
    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = self.http.request(method, format!("{}{path}", self.origin));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }
    async fn migrate(&self, token: &str) -> String {
        let expires_at = chrono::Utc::now().timestamp_millis() + 3_600_000;
        let (status, receipt) = self
            .call(
                reqwest::Method::POST,
                "/v2/anthropic/migrations",
                Some(token),
                Some(json!({"alias":"work","migration_id":"m-1","exclusive_owner":true,
                    "grant":{"access_token":"migrated","refresh_token":"migrated-refresh","expires_at":expires_at,"scopes":["user:inference","user:profile"]}})),
            )
            .await;
        assert_eq!(status, 200, "{receipt}");
        receipt["account_id"].as_str().unwrap().into()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|t| t.abort());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_cli_rotation_revokes_the_old_token_on_both_postgres_replicas() {
    let mut f = Fixture::new(None).await;
    let Some(url) = f.database_url.as_ref() else {
        eprintln!("PostgreSQL rotation coverage requires CLAUDECTL_TEST_DATABASE_URL");
        return;
    };
    let (_, human) = f.register(AMIR, "human-machine").await;
    let (_, me) = f
        .call(reqwest::Method::GET, "/v1/me", Some(&human), None)
        .await;
    let user = me["id"].as_str().unwrap();
    let replica = app::Server::open(app::Config {
        store: app::StoreConfig::Postgres(url.clone()),
        key: f._root.path().join("key"),
        allowed_users: vec![AMIR.into()],
        sso: None,
        metrics_token_hash: None,
        endpoints: Endpoints {
            api: "http://127.0.0.1:1".into(),
            token: "http://127.0.0.1:1/token".into(),
        },
    })
    .await
    .unwrap();
    let (second_origin, task) = serve(app::router(replica)).await;
    f.tasks.push(task);
    let issue = || {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_claudectl-server"))
            .args(["service-account", "issue", user, "--database-url", url])
            .args(["--allow-user", AMIR])
            .arg("--key-file")
            .arg(f._root.path().join("key"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        let token = String::from_utf8(output.stdout).unwrap();
        assert_eq!(token.lines().count(), 1);
        assert_eq!(token.trim().len(), 64);
        token.trim().to_owned()
    };
    let first = issue();
    for origin in [&f.origin, &second_origin] {
        assert_eq!(
            f.http
                .get(format!("{origin}/v1/me"))
                .bearer_auth(&first)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
    }
    let second = issue();
    assert_ne!(first, second);
    for origin in [&f.origin, &second_origin] {
        for (token, expected) in [(&first, 401), (&second, 200), (&human, 200)] {
            assert_eq!(
                f.http
                    .get(format!("{origin}/v1/me"))
                    .bearer_auth(token)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                expected
            );
        }
        let machines: Value = f
            .http
            .get(format!("{origin}/v1/devices"))
            .bearer_auth(&second)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            machines
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["id"] == "shared-service-account")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn only_an_enrolled_machine_of_an_allowed_user_gets_access() {
    let f = Fixture::new(None).await;
    let (_mac, mac) = f.register(AMIR, "mac").await;
    let (_other_id, other) = f.register("teammate@sawmills.ai", "laptop").await;
    let get = reqwest::Method::GET;

    assert_eq!(
        f.call(get.clone(), "/v2/anthropic/accounts", None, None)
            .await
            .0,
        401
    );
    assert_eq!(
        f.call(get.clone(), "/v2/anthropic/accounts", Some("guess"), None)
            .await
            .0,
        401
    );
    let (status, body) = f
        .call(get.clone(), "/v2/anthropic/accounts", Some(&other), None)
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (403, Some("user_not_allowed"))
    );

    let id = f.migrate(&mac).await;
    let (status, access) = f
        .call(
            reqwest::Method::POST,
            "/v2/anthropic/token",
            Some(&mac),
            Some(json!({"account_id":id})),
        )
        .await;
    assert_eq!(status, 200, "{access}");
    assert_eq!(access["provider"], "anthropic");
    assert_eq!(access["access_token"], "successor");
    assert!(!access.to_string().contains("refresh"));
    let (status, _) = f
        .call(
            reqwest::Method::POST,
            "/v2/anthropic/token",
            Some(&other),
            Some(json!({"account_id":id})),
        )
        .await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn machine_reset_listing_is_hidden_when_the_reset_gate_is_off() {
    let name = "machine_reset_listing_is_hidden_when_the_reset_gate_is_off";
    if common::rerun(name, &[]) {
        return;
    }
    let f = Fixture::new(None).await;
    let (_id, mac) = f.register(AMIR, "mac").await;
    let (status, body) = f
        .call(
            reqwest::Method::GET,
            "/v2/anthropic/resets",
            Some(&mac),
            None,
        )
        .await;
    assert_eq!((status, body["error"].as_str()), (404, Some("not_found")));
    let (status, body) = f
        .call(
            reqwest::Method::POST,
            "/v2/anthropic/resets/redeem",
            Some(&mac),
            Some(json!({"account_id":"missing"})),
        )
        .await;
    assert_eq!((status, body["error"].as_str()), (404, Some("not_found")));
}

#[tokio::test]
async fn waiting_live_usage_reads_do_not_block_cached_usage_or_token_requests() {
    let f = Fixture::new(None).await;
    let Some(url) = f.database_url.as_ref() else {
        eprintln!("Cross-replica usage admission coverage requires CLAUDECTL_TEST_DATABASE_URL");
        return;
    };
    let (_, mac) = f.register(AMIR, "mac").await;
    let id = f.migrate(&mac).await;
    let observed = chrono::Utc::now().timestamp_millis() - 300_001;
    let stored = claudectl::server::engine::Usage {
        data: Some(json!({"seven_day":{"utilization":98}})),
        observed_at: Some(observed),
        next_retry_at: 0,
        ..Default::default()
    };
    let sealed = claudectl::server::vault::encrypt(
        &f._root.path().join("key"),
        &serde_json::to_vec(&stored).unwrap(),
    )
    .unwrap();
    f.server.store().put_usage(&id, &sealed).await.unwrap();
    // Hold the shared poll lease, as when another replica is polling the provider.
    let peer = claudectl::server::store::PostgresStore::connect(url)
        .await
        .unwrap();
    let lease = peer
        .acquire_lease("__usage", 60_000)
        .await
        .unwrap()
        .unwrap();
    let start = Arc::new(tokio::sync::Barrier::new(129));
    let mut readers = tokio::task::JoinSet::new();
    for _ in 0..128 {
        let (http, origin, mac, id, start) = (
            f.http.clone(),
            f.origin.clone(),
            mac.clone(),
            id.clone(),
            start.clone(),
        );
        readers.spawn(async move {
            start.wait().await;
            http.get(format!("{origin}/v2/anthropic/usage?account_id={id}"))
                .bearer_auth(mac)
                .send()
                .await
        });
    }
    let started = tokio::time::Instant::now();
    start.wait().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let cached = tokio::time::timeout(
        Duration::from_secs(2),
        f.call(
            reqwest::Method::GET,
            &format!("/v2/anthropic/usage?account_id={id}&cached=true"),
            Some(&mac),
            None,
        ),
    )
    .await;
    let token = tokio::time::timeout(
        Duration::from_secs(2),
        f.call(
            reqwest::Method::POST,
            "/v2/anthropic/token",
            Some(&mac),
            Some(json!({"account_id":id})),
        ),
    )
    .await;
    // Keep the peer's lease held: queued reads must share the first request's budget,
    // rather than beginning a new 32-second wait when they finally gain admission.
    let responses = tokio::time::timeout_at(started + Duration::from_secs(39), async {
        let mut responses = Vec::new();
        while let Some(result) = readers.join_next().await {
            let response = result.unwrap().unwrap();
            let status = response.status().as_u16();
            responses.push((status, response.json::<Value>().await.unwrap()));
        }
        responses
    })
    .await;
    peer.release_lease(&lease, "__usage").await.unwrap();
    assert_eq!(cached.expect("live usage blocked a cached read").0, 200);
    assert_eq!(token.expect("live usage blocked token issuance").0, 200);
    let responses = responses.expect("a queued usage response exceeded the client window");
    assert!(started.elapsed() < Duration::from_secs(40));
    assert_eq!(responses.len(), 128);
    for (status, body) in responses {
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["data"]["seven_day"]["utilization"], 98);
        assert_eq!(body["stale"], true);
        assert!(body["error"].is_null());
        assert_eq!(body["observed_at"], observed);
        assert_eq!(body["next_retry_at"], 0);
    }
}

#[tokio::test]
async fn a_deleted_account_answers_gone_and_a_revoked_machine_is_refused() {
    let f = Fixture::new(None).await;
    let (mac_id, mac) = f.register(AMIR, "mac").await;
    let (_devbox_id, devbox) = f.register(AMIR, "devbox").await;
    let id = f.migrate(&mac).await;
    let (status, _) = f
        .call(
            reqwest::Method::DELETE,
            &format!("/v2/anthropic/accounts/{id}"),
            Some(&devbox),
            None,
        )
        .await;
    assert_eq!(status, 204);
    let (status, body) = f
        .call(
            reqwest::Method::POST,
            "/v2/anthropic/token",
            Some(&mac),
            Some(json!({"account_id":id})),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (410, Some("account_deleted"))
    );

    let (status, _) = f
        .call(
            reqwest::Method::POST,
            "/v1/devices/revoke",
            Some(&devbox),
            Some(json!({"id":mac_id})),
        )
        .await;
    assert_eq!(status, 204);
    assert_eq!(
        f.call(reqwest::Method::GET, "/v1/me", Some(&mac), None)
            .await
            .0,
        401
    );
    assert_eq!(
        f.call(reqwest::Method::GET, "/v1/me", Some(&devbox), None)
            .await
            .0,
        200
    );
}

#[tokio::test]
async fn a_machine_revoked_during_a_refresh_gets_no_token() {
    let release = Arc::new(Notify::new());
    let f = Fixture::new(Some(release.clone())).await;
    let (mac_id, mac) = f.register(AMIR, "mac").await;
    let (_devbox_id, devbox) = f.register(AMIR, "devbox").await;
    // The migration's forced refresh waits for one release.
    let migrate = {
        let release = release.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            release.notify_one();
        })
    };
    let id = f.migrate(&devbox).await;
    migrate.await.unwrap();
    let (status, access) = f
        .call(
            reqwest::Method::POST,
            "/v2/anthropic/token",
            Some(&mac),
            Some(json!({"account_id":id})),
        )
        .await;
    assert_eq!(status, 200, "{access}");

    let previous = access["revision"].as_str().unwrap().to_owned();
    let token = {
        let http = f.http.clone();
        let url = format!("{}/v2/anthropic/token", f.origin);
        let mac = mac.clone();
        let id = id.clone();
        tokio::spawn(async move {
            let response = http
                .post(url)
                .bearer_auth(mac)
                .json(&json!({"account_id":id,"previous_revision":previous}))
                .send()
                .await
                .unwrap();
            (response.status().as_u16(), response.text().await.unwrap())
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (status, _) = f
        .call(
            reqwest::Method::POST,
            "/v1/devices/revoke",
            Some(&devbox),
            Some(json!({"id":mac_id})),
        )
        .await;
    assert_eq!(status, 204);
    release.notify_one();
    let (status, body) = token.await.unwrap();
    assert_eq!(status, 401, "{body}");
    assert!(!body.contains("successor"));
}

#[tokio::test]
async fn metrics_scrapes_need_no_bearer_and_grant_no_machine_access() {
    let retired_scrape_token = "synthetic-retired-scrape-token";
    for configured in [false, true] {
        let hash =
            configured.then(|| claudectl::server::vault::digest(retired_scrape_token.as_bytes()));
        let f = Fixture::with_metrics_token(None, hash).await;
        for bearer in [None, Some("invalid"), Some(retired_scrape_token)] {
            let mut scrape = f.http.get(format!("{}/metrics", f.origin));
            if let Some(bearer) = bearer {
                scrape = scrape.bearer_auth(bearer);
            }
            let response = scrape.send().await.unwrap();
            assert_eq!(response.status(), 200, "configured={configured}");
            assert_eq!(
                response.headers()["content-type"],
                "text/plain; version=0.0.4; charset=utf-8"
            );
            let text = response.text().await.unwrap();
            assert!(!text.contains(retired_scrape_token));
            assert!(!text.contains("metrics_unauthorized"));
            assert_eq!(
                f.call(reqwest::Method::GET, "/v1/me", bearer, None).await.0,
                401
            );
            assert_eq!(
                f.call(
                    reqwest::Method::POST,
                    "/v2/anthropic/token",
                    bearer,
                    Some(json!({}))
                )
                .await
                .0,
                401
            );
        }
    }
}

#[tokio::test]
async fn an_unverified_account_has_its_own_error_until_its_grant_expires() {
    let f = Fixture::new(None).await;
    let (_mac_id, mac) = f.register(AMIR, "mac").await;
    f.synthetic.token_seconds.store(4, Ordering::SeqCst);
    let id = f.migrate(&mac).await;
    tokio::time::sleep(Duration::from_millis(4_100)).await;
    let usage = async || {
        let path = format!("/v2/anthropic/usage?account_id={id}");
        f.call(reqwest::Method::GET, &path, Some(&mac), None).await
    };
    let token = async || {
        let body = Some(json!({"account_id":id}));
        let path = "/v2/anthropic/token";
        f.call(reqwest::Method::POST, path, Some(&mac), body).await
    };
    // The refresh of the expired token succeeds; only the identity lookup fails.
    f.synthetic.identity_down.store(true, Ordering::SeqCst);
    let unverified = (503, json!({"error":"account_unverified"}));
    assert_eq!(usage().await, unverified);
    assert_eq!(token().await, unverified);
    let (status, read) = usage().await;
    assert_eq!(status, 200, "{read}");
    assert_eq!(read["error"], "account_unverified");
    assert_eq!(read["stale"], true);

    // An expired successor can never be verified: only a login renewal helps.
    tokio::time::sleep(Duration::from_millis(4_100)).await;
    let lost = (
        503,
        json!({"error":"account_unavailable_or_login_required"}),
    );
    assert_eq!(token().await, lost);
    let (status, read) = usage().await;
    assert_eq!(status, 200, "{read}");
    assert_eq!(read["error"], "login_required");

    let metrics = f
        .http
        .get(format!("{}/metrics", f.origin))
        .bearer_auth(&mac);
    let metrics = metrics.send().await.unwrap().text().await.unwrap();
    for (reason, count) in [
        ("account_unverified", 2),
        ("usage_account_unverified", 1),
        ("account_unavailable_or_login_required", 1),
        ("usage_login_required", 1),
    ] {
        let line =
            format!("claudectl_server_failed_requests_total{{reason=\"{reason}\"}} {count}\n");
        assert!(metrics.contains(&line), "{line} in {metrics}");
    }
}

#[tokio::test]
async fn metrics_count_failures_by_reason_with_the_last_failure_time() {
    let f = Fixture::new(None).await;
    let (_mac_id, mac) = f.register(AMIR, "mac").await;
    assert_eq!(
        f.call(reqwest::Method::GET, "/v1/me", Some("guess"), None)
            .await
            .0,
        401
    );
    let text = f
        .http
        .get(format!("{}/metrics", f.origin))
        .bearer_auth(&mac)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        text.contains("claudectl_server_failed_requests_total{reason=\"unauthorized\"} 1\n"),
        "{text}"
    );
    let now = chrono::Utc::now().timestamp();
    let last: i64 = text
        .lines()
        .find_map(|l| {
            l.strip_prefix(
                "claudectl_server_last_failure_timestamp_seconds{reason=\"unauthorized\"} ",
            )
        })
        .expect("last failure gauge")
        .parse()
        .unwrap();
    assert!((now - 5..=now).contains(&last));
    // Every rotation reason is exported before its first event.
    for reason in ["expired", "forced", "margin", "migration"] {
        for series in [
            "claudectl_token_rotations_total",
            "claudectl_token_last_rotation_timestamp_seconds",
        ] {
            let line = format!("{series}{{reason=\"{reason}\"}} 0\n");
            assert!(text.contains(&line), "{line} in {text}");
        }
    }
}

#[tokio::test]
async fn a_delete_that_cannot_persist_answers_503_and_an_unknown_account_404() {
    let f = Fixture::new(None).await;
    let (_mac_id, mac) = f.register(AMIR, "mac").await;
    let id = f.migrate(&mac).await;
    if f.file_store() {
        // A directory where the state file goes makes every write fail.
        let (file, saved) = (f.state.join("state.enc"), f.state.join("state.saved"));
        std::fs::rename(&file, &saved).unwrap();
        std::fs::create_dir(&file).unwrap();
        let (status, body) = f
            .call(
                reqwest::Method::DELETE,
                &format!("/v2/anthropic/accounts/{id}"),
                Some(&mac),
                None,
            )
            .await;
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(&saved, &file).unwrap();
        assert_eq!(
            (status, body["error"].as_str()),
            (503, Some("persistence_failed"))
        );
        let (status, _) = f
            .call(
                reqwest::Method::POST,
                "/v2/anthropic/token",
                Some(&mac),
                Some(json!({"account_id":id})),
            )
            .await;
        assert_eq!(status, 200);
    }
    let missing = "0".repeat(64);
    let (status, body) = f
        .call(
            reqwest::Method::DELETE,
            &format!("/v2/anthropic/accounts/{missing}"),
            Some(&mac),
            None,
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (404, Some("account_not_found"))
    );
}

#[tokio::test]
async fn shutdown_lets_a_refresh_in_progress_finish_and_persist() {
    let release = Arc::new(Notify::new());
    let root = tempfile::tempdir().unwrap();
    let (state, key) = (root.path().join("state"), root.path().join("key"));
    app::setup(&state, &key).unwrap();
    let store = match claudectl::server::testing::fresh_database().await.unwrap() {
        Some(url) => app::StoreConfig::Postgres(url),
        None => app::StoreConfig::File(state.clone()),
    };
    let (endpoints, _provider) = provider(Some(release.clone()), Arc::default()).await;
    let server = app::Server::open(app::Config {
        store,
        key,
        allowed_users: vec![AMIR.into()],
        sso: None,
        metrics_token_hash: None,
        endpoints,
    })
    .await
    .unwrap();
    let (_mac_id, mac) = app::register(server.store(), AMIR, "mac").await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(app::serve_until(server.clone(), listener, async {
        let _ = stopped.await;
    }));
    let http = reqwest::Client::new();
    // The migration's forced refresh waits for one release.
    release.notify_one();
    let expires_at = chrono::Utc::now().timestamp_millis() + 3_600_000;
    let receipt: Value = http
        .post(format!("{origin}/v2/anthropic/migrations"))
        .bearer_auth(&mac)
        .json(&json!({"alias":"work","migration_id":"m-1","exclusive_owner":true,
            "grant":{"access_token":"migrated","refresh_token":"migrated-refresh","expires_at":expires_at,"scopes":["user:inference","user:profile"]}}))
        .send().await.unwrap().json().await.unwrap();
    let id = receipt["account_id"].as_str().unwrap().to_owned();
    let access: Value = http
        .post(format!("{origin}/v2/anthropic/token"))
        .bearer_auth(&mac)
        .json(&json!({"account_id":id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pending = {
        let (http, origin, mac, id) = (http.clone(), origin.clone(), mac.clone(), id.clone());
        let previous = access["revision"].as_str().unwrap().to_owned();
        tokio::spawn(async move {
            http.post(format!("{origin}/v2/anthropic/token"))
                .bearer_auth(mac)
                .json(&json!({"account_id":id,"previous_revision":previous}))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    stop.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !serving.is_finished(),
        "shutdown did not wait for the refresh"
    );
    release.notify_one();
    assert_eq!(pending.await.unwrap(), 200);
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .expect("drain finished")
        .unwrap()
        .unwrap();
    let accounts = server
        .store()
        .accounts(&receipt_user(&server).await)
        .await
        .unwrap();
    assert_eq!(accounts.len(), 1);
}

async fn receipt_user(server: &app::Server) -> String {
    server.store().users().await.unwrap()[0].id.clone()
}

#[tokio::test]
async fn a_server_without_sso_offers_no_home_page_or_dashboard() {
    let f = Fixture::new(None).await;
    for path in ["/", "/accounts", "/accounts/sign-in"] {
        let (status, _) = f.call(reqwest::Method::GET, path, None, None).await;
        assert_eq!(status, 404, "{path}");
    }
    let (status, _) = f
        .call(reqwest::Method::POST, "/accounts/sign-out", None, None)
        .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn the_receipt_route_reports_the_admission_state() {
    let f = Fixture::new(None).await;
    let (_mac, mac) = f.register(AMIR, "mac").await;
    let get = reqwest::Method::GET;
    let (status, body) = f
        .call(
            get.clone(),
            "/v2/anthropic/migrations?migration_id=m-1",
            Some(&mac),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "none");
    assert!(body["receipt"].is_null());
    f.migrate(&mac).await;
    let (status, body) = f
        .call(
            get,
            "/v2/anthropic/migrations?migration_id=m-1",
            Some(&mac),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "complete");
    assert_eq!(body["receipt"]["migration_id"], "m-1");
}

#[tokio::test]
async fn a_migration_retried_after_its_account_was_deleted_answers_410() {
    let f = Fixture::new(None).await;
    let (_mac_id, mac) = f.register(AMIR, "mac").await;
    let id = f.migrate(&mac).await;
    let (status, _) = f
        .call(
            reqwest::Method::DELETE,
            &format!("/v2/anthropic/accounts/{id}"),
            Some(&mac),
            None,
        )
        .await;
    assert_eq!(status, 204);
    // A lost reply makes the client retry the same migration ID.
    let expires_at = chrono::Utc::now().timestamp_millis() + 3_600_000;
    let (status, body) = f
        .call(
            reqwest::Method::POST,
            "/v2/anthropic/migrations",
            Some(&mac),
            Some(json!({"alias":"work","migration_id":"m-1","exclusive_owner":true,
                "grant":{"access_token":"migrated","refresh_token":"migrated-refresh","expires_at":expires_at,"scopes":["user:inference","user:profile"]}})),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (410, Some("account_deleted")),
        "{body}"
    );
}

#[tokio::test]
async fn the_cancel_route_blocks_later_imports_and_refuses_after_commit() {
    let f = Fixture::new(None).await;
    let (_mac_id, mac) = f.register(AMIR, "mac").await;
    let post = reqwest::Method::POST;
    let (status, body) = f
        .call(
            post.clone(),
            "/v2/anthropic/migrations/cancel",
            Some(&mac),
            Some(json!({"alias":"work","migration_id":"m-9"})),
        )
        .await;
    assert_eq!(
        (status, body["state"].as_str()),
        (200, Some("cancelled")),
        "{body}"
    );
    let expires_at = chrono::Utc::now().timestamp_millis() + 3_600_000;
    let (status, body) = f
        .call(post.clone(), "/v2/anthropic/migrations", Some(&mac),
            Some(json!({"alias":"work","migration_id":"m-9","exclusive_owner":true,
                "grant":{"access_token":"migrated","refresh_token":"migrated-refresh","expires_at":expires_at,"scopes":["user:inference","user:profile"]}})))
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (409, Some("migration_cancelled")),
        "{body}"
    );
    f.migrate(&mac).await;
    let (status, body) = f
        .call(
            post,
            "/v2/anthropic/migrations/cancel",
            Some(&mac),
            Some(json!({"alias":"work","migration_id":"m-1"})),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (409, Some("migration_admitted")),
        "{body}"
    );
}

// ---------- Machine last-seen (SAW-12696 A) ----------

async fn devices_user(f: &Fixture, token: &str) -> String {
    f.server
        .store()
        .machine_by_token(&claudectl::server::vault::digest(token.as_bytes()))
        .await
        .unwrap()
        .unwrap()
        .user
}

async fn last_seen(f: &Fixture, token: &str) -> Option<i64> {
    f.server
        .store()
        .machine_by_token(&claudectl::server::vault::digest(token.as_bytes()))
        .await
        .unwrap()
        .unwrap()
        .last_seen_at
}

/// The last-seen write runs off the request path: wait for it a little.
async fn wait_seen(f: &Fixture, token: &str) -> Option<i64> {
    for _ in 0..40 {
        if let Some(at) = last_seen(f, token).await {
            return Some(at);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

#[tokio::test]
async fn a_machine_request_records_last_seen_at_most_every_five_minutes() {
    let f = Fixture::new(None).await;
    let (_mac_id, mac) = f.register(AMIR, "mac").await;
    assert_eq!(last_seen(&f, &mac).await, None);
    let before = chrono::Utc::now().timestamp_millis();
    assert_eq!(
        f.call(reqwest::Method::GET, "/v1/me", Some(&mac), None)
            .await
            .0,
        200
    );
    let first = wait_seen(&f, &mac).await.expect("last seen recorded");
    assert!(first >= before, "{first} < {before}");
    // A second request within 5 minutes writes nothing.
    assert_eq!(
        f.call(reqwest::Method::GET, "/v1/me", Some(&mac), None)
            .await
            .0,
        200
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(last_seen(&f, &mac).await, Some(first));
    // The machine list shows it.
    let (status, devices) = f
        .call(reqwest::Method::GET, "/v1/devices", Some(&mac), None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(devices[0]["last_seen_at"], first, "{devices}");
    assert!(devices[0].get("token_hash").is_none(), "{devices}");
    // Listings carry no verifier material (the type has no token hash).
    let listed = f
        .server
        .store()
        .machines(&devices_user(&f, &mac).await)
        .await
        .unwrap();
    assert_eq!(listed[0].last_seen_at, Some(first));
    // A revoked machine's token is refused and records nothing.
    let (old_id, old) = f.register(AMIR, "old").await;
    f.server
        .store()
        .revoke_machine(&old_id, None)
        .await
        .unwrap();
    assert_eq!(
        f.call(reqwest::Method::GET, "/v1/me", Some(&old), None)
            .await
            .0,
        401
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(last_seen(&f, &old).await, None);
}

#[tokio::test]
async fn a_failed_last_seen_write_still_serves_the_request_and_is_counted() {
    let f = Fixture::new(None).await;
    if !f.file_store() {
        return;
    }
    let (_mac_id, mac) = f.register(AMIR, "mac").await;
    // A directory where the state file goes makes every write fail.
    let (file, saved) = (f.state.join("state.enc"), f.state.join("state.saved"));
    std::fs::rename(&file, &saved).unwrap();
    std::fs::create_dir(&file).unwrap();
    let status = f
        .call(reqwest::Method::GET, "/v1/me", Some(&mac), None)
        .await
        .0;
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(&saved, &file).unwrap();
    assert_eq!(status, 200);
    let text = f
        .http
        .get(format!("{}/metrics", f.origin))
        .bearer_auth(&mac)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        text.contains("claudectl_server_failed_requests_total{reason=\"machine_seen_store\"} 1\n"),
        "{text}"
    );
}

#[tokio::test]
async fn the_last_seen_write_waits_five_minutes_then_writes_again() {
    let f = Fixture::new(None).await;
    let (id, mac) = f.register(AMIR, "mac").await;
    let store = f.server.store();
    let t = 1_800_000_000_000;
    assert!(store.seen_machine(&id, t).await.unwrap());
    assert!(!store.seen_machine(&id, t + 299_999).await.unwrap());
    assert!(store.seen_machine(&id, t + 300_001).await.unwrap());
    assert_eq!(last_seen(&f, &mac).await, Some(t + 300_001));
    // A revoked machine is never written.
    store.revoke_machine(&id, None).await.unwrap();
    assert!(!store.seen_machine(&id, t + 900_000).await.unwrap());
}

#[path = "server_http/loans.rs"]
mod loans;

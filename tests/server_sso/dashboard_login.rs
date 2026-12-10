use super::{Fixture, hidden};
use axum::http::StatusCode;
use claudectl::server::{engine::DASHBOARD_MACHINE, store::FlowTarget, vault};
use serde_json::{Value, json};
use std::{path::PathBuf, process::Command};

const CODE: &str = "pasted-code-sentinel";
const OTHER_STATE: &str = "other-state-sentinel";
const ACCESS: &str = "access-value-sentinel";
const REFRESH: &str = "refresh-value-sentinel";
pub(super) const UNRECOGNIZED_ACCESS: &str = "unrecognized-value-sentinel";

// Run the HTTP fixture in its own process so its real stderr can be checked even when
// other tests run in parallel. The child reads the log after each request finishes.
fn capture_stderr() -> Option<PathBuf> {
    const LOG: &str = "CLAUDECTL_TEST_DASHBOARD_LOGIN_STDERR";
    if let Some(path) = std::env::var_os(LOG) {
        return Some(path.into());
    }
    let file = tempfile::NamedTempFile::new().unwrap();
    let result = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "dashboard_login::login_failures", "--nocapture"])
        .env(LOG, file.path())
        .stderr(file.reopen().unwrap())
        .output()
        .unwrap();
    if !result.status.success() {
        let stderr = std::fs::read_to_string(file.path()).unwrap();
        let failure: Vec<_> = stderr
            .lines()
            .skip_while(|line| !line.starts_with("thread '"))
            .take(2)
            .collect();
        panic!("dashboard login fixture failed: {}", failure.join("\n"));
    }
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    None
}

fn grant(access: &str) -> Value {
    json!({"access_token":access, "refresh_token":REFRESH, "expires_in":3600, "scope":"user:profile user:inference"})
}

#[tokio::test]
async fn a_valid_renewal_can_retry_after_a_store_write_failure() {
    let f = Fixture::with_database(None).await;
    let email = "amir@sawmills.ai";
    let user = f.user_id(email);
    f.seed(&user, "saved").await;
    let id = f.account_id(&user, "saved").await.unwrap();
    let session = f.session(email).await;
    let page = f
        .get("/accounts/add", Some(&session))
        .await
        .text()
        .await
        .unwrap();
    let csrf = hidden(&page, "csrf");
    let fields = [("csrf", csrf.as_str()), ("account", id.as_str())];
    let renew = || f.post_form("/accounts/renew", &session, Some(&f.origin), &fields);
    // Reads still work from memory. Only the write of the new login flow fails.
    let state = f._root.path().join("state/state.enc");
    std::fs::rename(&state, state.with_extension("offline")).unwrap();
    std::fs::create_dir(&state).unwrap();
    let response = renew().await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let html = response.text().await.unwrap();
    assert!(html.contains("Claude sign-in could not start"));
    assert!(html.contains("try starting the sign-in or renewal again"));
    assert!(html.contains(r#"<a href="/accounts">Back to accounts</a>"#));
    assert!(!html.contains("new alias") && !html.contains("/accounts/sign-in"));
    std::fs::remove_dir(&state).unwrap();
    std::fs::rename(state.with_extension("offline"), &state).unwrap();
    let retry = renew().await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert!(
        retry
            .text()
            .await
            .unwrap()
            .contains(r#"action="/accounts/login""#)
    );
}

#[tokio::test]
async fn machine_login_keeps_its_published_failure_reasons() {
    let f = Fixture::new().await;
    let user = f.user_id("amir@sawmills.ai");
    let machine = "test-machine";
    let _session = f.session("amir@sawmills.ai").await;
    f.machine(&user, machine).await;
    let login = f
        .server
        .engine()
        .start_login(&user, machine, "work", false)
        .await
        .unwrap();
    for (id, code, expected) in [
        ("invalid", CODE, "login_incomplete_grant_retained"),
        (&"0".repeat(64), CODE, "login_incomplete_grant_retained"),
        (login.id.as_str(), CODE, "login_incomplete_grant_retained"),
        (&login.id, "#wrong", "login_state_mismatch"),
        (&login.id, "code#", "login_state_mismatch"),
    ] {
        let response = f
            .http
            .post(format!("{}/v2/anthropic/login/complete", f.origin))
            .bearer_auth(machine)
            .json(&json!({"id":id, "code":code}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.json::<Value>().await.unwrap()["error"], expected);
    }
}

// Seed a past deadline using the store shared by both test backends. A distinct ID
// keeps the original flow intact and avoids a five-minute wall-clock wait.
async fn expired_login(f: &Fixture, user: &str, id: &str) -> String {
    let mut row = f.server.store().flow(user, id).await.unwrap().unwrap();
    let key = f._root.path().join("key");
    let mut flow: Value =
        serde_json::from_slice(&vault::decrypt(&key, &row.sealed).unwrap()).unwrap();
    flow["expires_at"] = json!(0);
    row.sealed = vault::encrypt(&key, &serde_json::to_vec(&flow).unwrap()).unwrap();
    let id = "e".repeat(64);
    assert!(
        f.server
            .store()
            .put_flow(&id, &row, FlowTarget::New)
            .await
            .unwrap()
    );
    id
}

#[tokio::test]
async fn login_failures() {
    let Some(log) = capture_stderr() else { return };
    let f = Fixture::new().await;
    let email = "amir@sawmills.ai";
    let user = f.user_id(email);
    f.seed(&user, "saved").await;
    let session = f.session(email).await;
    let csrf = hidden(
        &f.get("/accounts/add", Some(&session))
            .await
            .text()
            .await
            .unwrap(),
        "csrf",
    );
    let origin = Some(f.origin.as_str());

    enum Attempt {
        AddExisting,
        MissingLogin,
        Paste(String),
        Expired,
        Exchange(StatusCode, Value),
        Renew(Value),
    }
    let wrong_state = format!("{CODE}#{OTHER_STATE}");
    for (attempt, reason, title, detail, diagnostic) in [
        (
            Attempt::AddExisting,
            "login_alias_unavailable",
            "Check the server account alias",
            "renew its sign-in",
            "existing alias",
        ),
        (
            Attempt::MissingLogin,
            "login_not_completed",
            "Claude sign-in could not finish",
            "start a new Claude sign-in",
            "login not found",
        ),
        (
            Attempt::Paste(CODE.into()),
            "login_invalid_code",
            "The sign-in code is incomplete",
            "full code#state",
            "paste code#state",
        ),
        (
            Attempt::Paste(wrong_state),
            "login_state_mismatch",
            "The code does not match this sign-in",
            "same Claude sign-in tab",
            "state mismatch",
        ),
        (
            Attempt::Expired,
            "login_expired",
            "The Claude sign-in expired",
            "five minutes",
            "login expired",
        ),
        (
            Attempt::Exchange(StatusCode::BAD_REQUEST, json!({"error":REFRESH})),
            "login_exchange_rejected",
            "Claude rejected the sign-in code",
            "start a new Claude sign-in",
            "HTTP 400",
        ),
        (
            Attempt::Exchange(StatusCode::OK, grant(UNRECOGNIZED_ACCESS)),
            "login_identity_lookup_failed",
            "Claude could not confirm the account",
            "reload this page",
            "identity lookup rejected",
        ),
        (
            Attempt::Renew(grant(ACCESS)),
            "login_identity_changed",
            "The Claude account or organization changed",
            "remove the server account and add it again",
            "changed Claude identity",
        ),
        (
            Attempt::Exchange(StatusCode::OK, grant("token-saved")),
            "login_identity_already_exists",
            "This Claude account and workspace are already added",
            "choose the other workspace or account",
            "already added",
        ),
        (
            Attempt::Exchange(StatusCode::OK, json!({"access_token":ACCESS})),
            "login_incomplete_grant_retained",
            "Claude sign-in needs another check",
            "check whether the account was saved",
            "login response invalid",
        ),
    ] {
        let renew = matches!(attempt, Attempt::Renew(_));
        let starting = matches!(attempt, Attempt::AddExisting);
        let login = f
            .server
            .engine()
            .start_login(
                &user,
                DASHBOARD_MACHINE,
                if renew { "saved" } else { "new" },
                renew,
            )
            .await
            .unwrap();
        let state = reqwest::Url::parse(&login.authorize_url)
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == "state")
            .unwrap()
            .1
            .into_owned();
        let mut id = login.id;
        let mut code = format!("{CODE}#{state}");
        match attempt {
            Attempt::Expired => id = expired_login(&f, &user, &id).await,
            Attempt::MissingLogin => id = "0".repeat(64),
            Attempt::Paste(pasted) => code = pasted,
            Attempt::Exchange(status, body) => {
                *f.issuer.claude_exchange.lock().unwrap() = Some((status, body))
            }
            Attempt::Renew(body) => {
                *f.issuer.claude_exchange.lock().unwrap() = Some((StatusCode::OK, body))
            }
            Attempt::AddExisting => {}
        }
        let response = if starting {
            f.post_form(
                "/accounts/add",
                &session,
                origin,
                &[("csrf", &csrf), ("alias", "saved")],
            )
            .await
        } else {
            f.post_form(
                "/accounts/login",
                &session,
                origin,
                &[("csrf", &csrf), ("login", &id), ("code", &code)],
            )
            .await
        };
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{reason}");
        assert_eq!(response.headers()["cache-control"], "no-store");
        let html = response.text().await.unwrap();
        let stderr = std::fs::read_to_string(&log).unwrap();
        for secret in [
            CODE,
            OTHER_STATE,
            ACCESS,
            REFRESH,
            UNRECOGNIZED_ACCESS,
            &state,
            &csrf,
        ] {
            assert!(
                !html.contains(secret) && !stderr.contains(secret),
                "{reason} exposed a private value"
            );
        }
        assert!(
            html.contains(&format!(r#"<h1 id="page-title">{title}</h1>"#)),
            "{reason}: missing title"
        );
        assert!(
            html.to_lowercase().contains(&detail.to_lowercase()),
            "{reason}: missing recovery step"
        );
        assert!(
            html.contains(r#"<a href="/accounts">Back to accounts</a>"#),
            "{reason}"
        );
        assert!(!html.contains("/accounts/sign-in"), "{reason}");
        let operation = if starting {
            "dashboard_login_start"
        } else {
            "dashboard_login_complete"
        };
        let event = stderr
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|event| event["operation"] == operation && event["reason"] == reason)
            .unwrap_or_else(|| panic!("{reason}: missing {operation} log"));
        let error = event["error"].as_str().expect("formatted engine error");
        assert!(
            error.contains(diagnostic),
            "{reason}: missing engine diagnostic"
        );
    }
}

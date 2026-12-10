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
    assert!(
        result.status.success(),
        "{}",
        std::fs::read_to_string(file.path()).unwrap()
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    None
}

fn grant(access: &str) -> Value {
    json!({"access_token":access, "refresh_token":REFRESH, "expires_in":3600, "scope":"user:profile user:inference"})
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

    for (reason, title, detail) in [
        (
            "login_not_started",
            "Claude sign-in could not start",
            "renew its sign-in",
        ),
        (
            "login_not_completed",
            "Claude sign-in could not finish",
            "start a new Claude sign-in",
        ),
        (
            "login_invalid_code",
            "The sign-in code is incomplete",
            "full code#state",
        ),
        (
            "login_state_mismatch",
            "The code belongs to another sign-in",
            "same Claude sign-in tab",
        ),
        (
            "login_expired",
            "The Claude sign-in expired",
            "five minutes",
        ),
        (
            "login_exchange_rejected",
            "Claude rejected the sign-in code",
            "start a new Claude sign-in",
        ),
        (
            "login_identity_lookup_failed",
            "Claude could not confirm the account",
            "submit the form again",
        ),
        (
            "login_identity_changed",
            "The Claude account or organization changed",
            "remove the server account and add it again",
        ),
        (
            "login_incomplete_grant_retained",
            "Claude sign-in needs another check",
            "check whether the account was saved",
        ),
    ] {
        let renew = reason == "login_identity_changed";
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
        let exchange = match reason {
            "login_exchange_rejected" => Some((StatusCode::BAD_REQUEST, json!({"error":REFRESH}))),
            "login_identity_changed" => Some((StatusCode::OK, grant(ACCESS))),
            "login_identity_lookup_failed" => Some((StatusCode::OK, grant(UNRECOGNIZED_ACCESS))),
            "login_incomplete_grant_retained" => {
                Some((StatusCode::OK, json!({"access_token":ACCESS})))
            }
            _ => None,
        };
        *f.issuer.claude_exchange.lock().unwrap() = exchange;
        match reason {
            "login_expired" => id = expired_login(&f, &user, &id).await,
            "login_not_completed" => id = "0".repeat(64),
            "login_invalid_code" => code = CODE.into(),
            "login_state_mismatch" => code = format!("{CODE}#{OTHER_STATE}"),
            _ => {}
        }
        let starting = reason == "login_not_started";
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
        assert!(!error.is_empty());
        match reason {
            "login_not_started" => assert!(error.contains("existing alias")),
            "login_exchange_rejected" => assert!(error.contains("HTTP 400")),
            "login_incomplete_grant_retained" => assert!(error.contains("login response invalid")),
            _ => {}
        }
    }
}

//! Personal loans through the browser, using the real store and synthetic OIDC.
use super::{Fixture, hidden};
use claudectl::server::{testing, vault};
use reqwest::Response;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;

const OWNER: &str = "alex@sawmills.ai";
const OTHER: &str = "dev@sawmills.ai";
const THIRD: &str = "third@sawmills.ai";
const MACHINE: &str = "laptop-0123456789ab";
const NEW: &str = "/accounts/loans/new";
const REVIEW: &str = "/accounts/loans/review";
const CREATE: &str = "/accounts/loans/create";
const END: &str = "/accounts/loans/end";

struct Loans {
    f: Fixture,
    owner: String,
    other: String,
    csrf: String,
    account: String,
    selection: String,
}

async fn page(f: &Fixture, cookie: &str, path: &str) -> String {
    let response = f.get(path, Some(cookie)).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let body = response.text().await.unwrap();
    for private in [
        "ctl_loan_",
        "token-work",
        "refresh-work",
        &vault::digest(MACHINE.as_bytes()),
    ] {
        assert!(!body.contains(private), "private data in HTML");
    }
    body
}

impl Loans {
    async fn new() -> Self {
        Self::with_database(testing::fresh_database().await.unwrap()).await
    }

    async fn with_database(database: Option<String>) -> Self {
        let f = Fixture::with_logins(database, &[OWNER, OTHER, THIRD]).await;
        let owner = f.session(OWNER).await;
        let other = f.session(OTHER).await;
        let user = f.user_id(OWNER);
        f.machine(&user, MACHINE).await;
        f.machine(&f.user_id(OTHER), "other-machine").await;
        f.seed(&user, "work").await;
        let account = f.account_id(&user, "work").await.unwrap();
        let body = page(&f, &owner, &format!("{NEW}?account={account}")).await;
        assert!(!body.contains("http-equiv=\"refresh\""));
        assert!(body.contains("value=\"unlimited\""));
        let selection = body
            .split_once("<option value=\"")
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
            .to_owned();
        assert!(selection.starts_with(&account));
        assert!(body.contains("selected>work</option>"));
        let csrf = hidden(&body, "csrf");
        Self {
            f,
            owner,
            other,
            csrf,
            account,
            selection,
        }
    }

    fn fields<'a>(&'a self, to: Option<&'a str>, duration: &'a str) -> Vec<(&'a str, &'a str)> {
        let mut fields = vec![
            ("csrf", self.csrf.as_str()),
            ("account", &self.selection),
            ("machine", MACHINE),
            ("duration", duration),
            ("kind", if to.is_some() { "login" } else { "file" }),
        ];
        if let Some(to) = to {
            fields.push(("to", to));
        }
        fields
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Response {
        self.f
            .post_form(path, &self.owner, Some(&self.f.origin), fields)
            .await
    }

    async fn review(&self, to: Option<&str>, duration: &str) -> String {
        let response = self.post(REVIEW, &self.fields(to, duration)).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = response.text().await.unwrap();
        assert!(body.contains("Review loan"));
        assert_eq!(body.contains("data-loan-download>"), to.is_none());
        assert_eq!(body.contains("chmod 600"), to.is_none());
        assert!(body.contains(if to.is_some() {
            OTHER
        } else {
            "Create and download file"
        }));
        assert!(body.contains(if duration == "unlimited" {
            "No expiry"
        } else {
            duration
        }));
        assert!(!body.contains("ctl_loan_"));
        assert!(!body.contains(&vault::digest(MACHINE.as_bytes())));
        hidden(&body, "id")
    }

    async fn confirm(&self, path: &str, id: &str) -> Response {
        self.post(path, &[("csrf", &self.csrf), ("id", id)]).await
    }

    async fn list(&self) -> Vec<Value> {
        self.f
            .http
            .get(format!("{}/v2/anthropic/loans", self.f.origin))
            .bearer_auth(MACHINE)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn named_grants_share_the_cli_catalog_and_only_the_owner_can_manage_the_account() {
    let l = Loans::new().await;
    let f = &l.f;
    let user = f.user_id(OWNER);
    f.seed(&user, "unshared").await;
    *f.issuer.usage.lock().unwrap() =
        Some(serde_json::from_str(include_str!("../fixtures/limit-reset-offers.json")).unwrap());
    f.server
        .engine()
        .usage(&user, &l.account, false)
        .await
        .unwrap();
    let reads = f.issuer.usage_reads.load(Ordering::SeqCst);
    let id = l.review(Some("DEV@sawmills.ai"), "unlimited").await;
    assert!(l.list().await.is_empty());
    let (a, b) = tokio::join!(l.confirm(CREATE, &id), l.confirm(CREATE, &id));
    let mut statuses = [a.status().as_u16(), b.status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [303, 409]);
    let active = l.list().await;
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["to_user_id"], f.user_id(OTHER));
    assert!(active[0]["expires_at"].is_null());
    let first = active[0]["id"].as_str().unwrap();
    let owner = page(f, &l.owner, "/accounts").await;
    for text in [
        "Lend account",
        "To dev@sawmills.ai",
        "Revoke loan",
        "No expiry",
        first,
    ] {
        assert!(owner.contains(text), "missing {text}");
    }

    // Create an overlapping loan through the machine API. Both appear in the
    // dashboard, with the longest-lived one providing the single catalog entry.
    let account = f
        .server
        .engine()
        .accounts(&user)
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.account_id == l.account)
        .unwrap();
    let second = f.http.post(format!("{}/v2/anthropic/loans", f.origin))
        .bearer_auth(MACHINE)
        .json(&json!({"account_id":l.account, "identity":account.identity, "to":f.user_id(OTHER), "duration_seconds":7200}))
        .send().await.unwrap().error_for_status().unwrap().json::<Value>().await.unwrap();
    let second = second["loan"]["id"].as_str().unwrap();
    let incoming = page(f, &l.other, "/accounts").await;
    for text in [
        "alex/work",
        "From alex@sawmills.ai",
        "claudectl run alex/work",
        "Return loan",
        "UTC",
        first,
        second,
    ] {
        assert!(incoming.contains(text), "missing {text}");
    }
    assert_eq!(incoming.matches("class=\"loan-row\"").count(), 2);
    assert_eq!(incoming.matches("class=\"account-cell\"").count(), 1);
    assert!(incoming.contains(&format!("href=\"#loan-{first}\"")));
    for text in [
        MACHINE,
        &l.account,
        "unshared",
        "class=\"offer-pill\"",
        "synthetic-grant-not-for-display",
        "resets available",
        "/accounts/reset",
        "/accounts/manage?",
        "Lend account",
    ] {
        assert!(!incoming.contains(text), "owner-only data in borrowed view");
    }
    assert_eq!(f.issuer.usage_reads.load(Ordering::SeqCst), reads);
    for path in [NEW, "/accounts/manage"] {
        assert_eq!(
            f.get(&format!("{path}?account=loan-{first}"), Some(&l.other))
                .await
                .status(),
            404
        );
    }
    let third = f.session(THIRD).await;
    let unrelated = page(f, &third, "/accounts/add").await;
    assert!(!page(f, &third, "/accounts").await.contains(first));
    let act = |cookie, csrf| async move {
        f.post_form(
            END,
            cookie,
            Some(&f.origin),
            &[("csrf", csrf), ("id", first)],
        )
        .await
        .status()
    };
    let third_csrf = hidden(&unrelated, "csrf");
    let other_csrf = hidden(&incoming, "csrf");
    assert_eq!(act(&third, &third_csrf).await, 404);
    assert_eq!(act(&l.other, &other_csrf).await, 303);
    assert_eq!(l.confirm(END, first).await.status(), 404);
    let still = page(f, &l.other, "/accounts").await;
    assert!(still.contains(second) && !still.contains(first));
    assert_eq!(l.confirm(END, second).await.status(), 303);
    assert!(!page(f, &l.other, "/accounts").await.contains("alex/work"));
    assert!(l.list().await.is_empty());
    let audit = f.audit_lines().await;
    assert!(audit.iter().any(|e| e["operation"] == "loan_create"
        && e["target"] == first
        && e["machine"] == MACHINE
        && e["actor"] == "dashboard:alex@sawmills.ai"));
    assert!(audit.iter().any(|e| e["operation"] == "loan_end"
        && e["target"] == first
        && e["actor"] == "dashboard:dev@sawmills.ai"));
}

#[tokio::test]
async fn job_file_download_is_one_time_private_and_works_with_the_cli_until_revoked() {
    let l = Loans::new().await;
    let review = l.review(None, "2w").await;
    let response = l.confirm(CREATE, &review).await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    let active = l.list().await;
    let id = active[0]["id"].as_str().unwrap();
    assert_eq!(
        response.headers()["content-disposition"],
        format!("attachment; filename=\"claudectl-loan-{id}.token\"")
    );
    assert!(
        active[0]["expires_at"].as_i64().unwrap()
            > chrono::Utc::now().timestamp_millis() + 13 * 86_400_000
    );
    let file = response.bytes().await.unwrap();
    assert!(file.starts_with(b"ctl_loan_") && file.ends_with(b"\n"));
    assert_eq!(l.confirm(CREATE, &review).await.status(), 409);
    assert_eq!(l.list().await.len(), 1);
    let body = page(&l.f, &l.owner, "/accounts").await;
    assert!(body.contains("Job file") && body.contains(id));
    assert!(!page(&l.f, &l.other, "/accounts").await.contains(id));
    assert!(
        !serde_json::to_string(&l.f.audit_lines().await)
            .unwrap()
            .contains("ctl_loan_")
    );
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("job.token");
    vault::create_secret(&path, &file).unwrap();
    let cli = || {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_claudectl"));
        cmd.env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("CLAUDECTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env("CLAUDECTL_SERVER_URL", &l.f.origin)
            .env("CLAUDECTL_LOAN_FILE", &path)
            .args(["server", "accounts", "--json"]);
        tokio::task::spawn_blocking(move || cmd.output().unwrap())
    };
    let result = cli().await.unwrap();
    assert!(result.status.success());
    let accounts: Vec<Value> = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0]["alias"], "work");
    assert_eq!(l.confirm(END, id).await.status(), 303);
    assert!(!cli().await.unwrap().status.success());
}

#[tokio::test]
async fn browser_grants_need_an_explicit_destination_duration_and_owned_machine() {
    let l = Loans::new().await;
    let f = &l.f;
    for (to, duration, status) in [
        (" ", "1h", 400),
        (OWNER, "1h", 400),
        ("missing@example.com", "1h", 404),
        (OTHER, "0", 400),
        (OTHER, "", 400),
        (OTHER, "18446744073709551615w", 400),
    ] {
        assert_eq!(
            l.post(REVIEW, &l.fields(Some(to), duration)).await.status(),
            status
        );
    }
    let mut mixed = l.fields(None, "1h");
    mixed.push(("to", OTHER));
    assert_eq!(l.post(REVIEW, &mixed).await.status(), 400);
    f.machine(&f.user_id(OWNER), "shared-service-account").await;
    for id in ["shared-service-account", "other-machine"] {
        let mut fields = l.fields(None, "1h");
        fields
            .iter_mut()
            .find(|(name, _)| *name == "machine")
            .unwrap()
            .1 = id;
        assert_eq!(l.post(REVIEW, &fields).await.status(), 403);
        assert!(!page(f, &l.owner, NEW).await.contains(id));
    }
    let mut fields = l.fields(None, "1h");
    let csrf = hidden(&page(f, &l.other, "/accounts/add").await, "csrf");
    fields[0].1 = &csrf;
    assert_eq!(
        f.post_form(REVIEW, &l.other, Some(&f.origin), &fields)
            .await
            .status(),
        409
    );
    let store = f.server.store();
    store.record_user("another-subject", OTHER).await.unwrap();
    assert_eq!(
        l.post(REVIEW, &l.fields(Some(OTHER), "1h")).await.status(),
        409
    );
    let review = l.review(Some(&f.user_id(OTHER)), "30m").await;
    store.set_user_enabled(OTHER, false).await.unwrap();
    assert_eq!(l.confirm(CREATE, &review).await.status(), 404);
    assert!(l.list().await.is_empty());
}

#[tokio::test]
async fn racing_returns_and_revocations_record_only_the_winning_actor() {
    let l = Loans::new().await;
    let review = l.review(Some(OTHER), "1h").await;
    assert_eq!(l.confirm(CREATE, &review).await.status(), 303);
    let active = l.list().await;
    let id = active[0]["id"].as_str().unwrap();
    let other_csrf = hidden(&page(&l.f, &l.other, "/accounts").await, "csrf");
    let fields = [("csrf", other_csrf.as_str()), ("id", id)];
    let (owner, other) = tokio::join!(
        l.confirm(END, id),
        l.f.post_form(END, &l.other, Some(&l.f.origin), &fields),
    );
    let winner = match (owner.status().as_u16(), other.status().as_u16()) {
        (303, 404) => OWNER,
        (404, 303) => OTHER,
        pair => panic!("unexpected responses {pair:?}"),
    };
    let log = l.f.audit_lines().await;
    let ends: Vec<_> = log
        .iter()
        .filter(|e| e["operation"] == "loan_end")
        .collect();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0]["target"], id);
    assert_eq!(ends[0]["actor"], format!("dashboard:{winner}"));
    assert!(l.list().await.is_empty());
}

#[tokio::test]
async fn a_postgres_audit_outage_blocks_new_loans_but_preserves_revocation_and_its_actor() {
    let Some(url) = testing::fresh_database().await.unwrap() else {
        return;
    };
    let (sql, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let l = Loans::with_database(Some(url)).await;
    let review = l.review(Some(OTHER), "1h").await;
    assert_eq!(l.confirm(CREATE, &review).await.status(), 303);
    let active = l.list().await;
    let id = active[0]["id"].as_str().unwrap();
    // Reject only new audit appends in this test's throwaway database.
    sql.batch_execute("ALTER TABLE audit_events ADD CONSTRAINT audit_down CHECK (false) NOT VALID")
        .await
        .unwrap();
    for to in [Some(OTHER), None] {
        let refused = l.review(to, "1h").await;
        assert_eq!(l.confirm(CREATE, &refused).await.status(), 503);
        assert_eq!(l.list().await.len(), 1);
    }
    assert_eq!(l.confirm(END, id).await.status(), 303);
    assert!(l.list().await.is_empty());
    assert_eq!(l.confirm(END, id).await.status(), 404);
    assert!(
        !page(&l.f, &l.other, "/accounts")
            .await
            .contains("alex/work")
    );
    sql.batch_execute("ALTER TABLE audit_events DROP CONSTRAINT audit_down")
        .await
        .unwrap();
    let rows: i64 = sql
        .query_one(
            "SELECT count(*) FROM enrollment WHERE kind = 'personal_loan'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(rows, 1, "failed creations must roll back completely");
    let next = l.review(Some(OTHER), "30m").await;
    assert_eq!(l.confirm(CREATE, &next).await.status(), 303);
    let log = l.f.audit_lines().await;
    let loans: Vec<_> = log
        .iter()
        .filter(|e| e["operation"].as_str().unwrap().starts_with("loan_"))
        .collect();
    assert_eq!(loans.len(), 3);
    assert_eq!(loans[0]["operation"], "loan_create");
    assert_eq!(loans[1]["operation"], "loan_end");
    assert_eq!(loans[1]["target"], id);
    assert_eq!(loans[1]["actor"], format!("dashboard:{OWNER}"));
    assert_eq!(loans[2]["operation"], "loan_create");
}

#[tokio::test]
async fn preparing_a_review_keeps_markers_for_consumed_and_expired_reviews() {
    use claudectl::server::store::EnrollmentRow;

    const KIND: &str = "dashboard_loan_review";
    let l = Loans::new().await;
    let store = l.f.server.store();
    let first = l.review(Some(OTHER), "2h").await;
    assert_eq!(l.confirm(CREATE, &first).await.status(), 303);
    let active = l.review(Some(OTHER), "1h").await;
    let row = EnrollmentRow {
        lookup: None,
        sealed: vec![1],
        expires_at: 1,
        consumed: false,
    };
    for kind in [KIND, "session", "personal_loan", "loan_end_audit"] {
        store.put_enrollment(kind, "old", &row).await.unwrap();
    }
    let used = EnrollmentRow {
        expires_at: i64::MAX,
        ..row
    };
    store.put_enrollment(KIND, "used", &used).await.unwrap();
    assert!(
        store
            .consume_enrollment(KIND, "used", 0)
            .await
            .unwrap()
            .is_some()
    );

    let latest = l.review(Some(OTHER), "30m").await;
    // Read before the original expiry to distinguish a tombstone from a
    // missing row. Even a stale clock must not make the old review usable.
    for (key, expiry) in [("old", 1), ("used", i64::MAX)] {
        let marker = store.enrollment(KIND, key, 0).await.unwrap().unwrap();
        assert!(marker.consumed);
        assert!(marker.sealed.is_empty());
        assert_eq!(marker.expires_at, expiry);
        assert_eq!(marker.lookup.as_deref(), Some("retired"));
        assert!(
            store
                .consume_enrollment(KIND, key, 0)
                .await
                .unwrap()
                .is_none()
        );
    }
    for kind in ["session", "personal_loan", "loan_end_audit"] {
        let untouched = store.enrollment(kind, "old", 0).await.unwrap().unwrap();
        assert!(!untouched.consumed);
        assert_eq!(untouched.sealed, vec![1]);
        assert_eq!(untouched.expires_at, 1);
    }
    assert_eq!(l.confirm(CREATE, &first).await.status(), 409);
    for review in [&active, &latest] {
        assert_eq!(l.confirm(CREATE, review).await.status(), 303);
    }
    assert_eq!(l.list().await.len(), 3);
}

#[tokio::test]
async fn all_loan_writes_require_the_origin_form_token_and_recent_session() {
    let l = Loans::new().await;
    let f = &l.f;
    let review = l.review(Some(OTHER), "1h").await;
    let same_user = f.session(OWNER).await;
    let csrf = hidden(&page(f, &same_user, NEW).await, "csrf");
    assert_eq!(
        f.post_form(
            CREATE,
            &same_user,
            Some(&f.origin),
            &[("csrf", &csrf), ("id", &review)]
        )
        .await
        .status(),
        409
    );
    let fields = l.fields(Some(OTHER), "1h");
    let confirmation = [("csrf", l.csrf.as_str()), ("id", &review)];
    for (path, fields) in [
        (REVIEW, fields.as_slice()),
        (CREATE, &confirmation),
        (END, &confirmation),
    ] {
        for origin in [None, Some("https://other.example")] {
            assert_eq!(
                f.post_form(path, &l.owner, origin, fields).await.status(),
                403
            );
        }
        let mut wrong = fields.to_vec();
        wrong[0].1 = "wrong";
        assert_eq!(l.post(path, &wrong).await.status(), 403);
    }
    let key = vault::digest(l.owner.split_once('=').unwrap().1.as_bytes());
    let store = f.server.store();
    let now = chrono::Utc::now().timestamp_millis();
    let session = store
        .enrollment("session", &key, now)
        .await
        .unwrap()
        .unwrap();
    let old = vault::encrypt(
        &f._root.path().join("key"),
        &serde_json::to_vec(&json!({
            "user": f.user_id(OWNER), "email": OWNER, "signed_in_at": now - 601_000
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        store
            .swap_enrollment("session", &key, &session.sealed, &old)
            .await
            .unwrap()
    );
    for response in [
        f.get(NEW, Some(&l.owner)).await,
        l.post(REVIEW, &fields).await,
        l.confirm(CREATE, &review).await,
        l.confirm(END, &review).await,
    ] {
        assert_eq!(response.status(), 303);
        assert_eq!(response.headers()["location"], "/accounts/sign-in");
    }
    assert!(l.list().await.is_empty());
    assert!(
        store
            .swap_enrollment("session", &key, &old, &session.sealed)
            .await
            .unwrap()
    );
    assert_eq!(l.confirm(CREATE, &review).await.status(), 303);
}

#[tokio::test]
async fn loan_reviews_do_not_survive_source_removal_or_machine_revocation() {
    let l = Loans::new().await;
    let f = &l.f;
    let user = f.user_id(OWNER);
    let id = l.review(None, "1h").await;
    let active = l.review(Some(OTHER), "1h").await;
    assert_eq!(l.confirm(CREATE, &active).await.status(), 303);
    assert!(page(f, &l.other, "/accounts").await.contains("alex/work"));
    f.server
        .engine()
        .remove(&user, MACHINE, &l.account)
        .await
        .unwrap();
    f.server
        .engine()
        .admit(
            &user,
            "work",
            "replacement",
            claudectl::server::engine::Grant {
                access_token: "new-account".into(),
                refresh_token: "new-grant".into(),
                expires_at: chrono::Utc::now().timestamp_millis() + 3_600_000,
                scopes: vec!["user:inference".into(), "user:profile".into()],
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(l.confirm(CREATE, &id).await.status(), 409);
    assert_eq!(l.post(REVIEW, &l.fields(None, "1h")).await.status(), 409);
    assert!(!page(f, &l.other, "/accounts").await.contains("alex/work"));
    assert!(l.list().await.is_empty());
    let selection = page(f, &l.owner, NEW).await;
    let selection = selection
        .split_once("<option value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let mut fields = l.fields(Some(OTHER), "1h");
    fields[1].1 = selection;
    let id = hidden(&l.post(REVIEW, &fields).await.text().await.unwrap(), "id");
    assert!(
        f.server
            .store()
            .revoke_machine(MACHINE, Some(&user))
            .await
            .unwrap()
    );
    assert_eq!(l.confirm(CREATE, &id).await.status(), 403);
    let body = page(f, &l.owner, "/accounts").await;
    assert!(!body.contains("Lend account"));
    assert!(body.contains("claudectl server connect"));
}

#[tokio::test]
async fn the_dashboard_escapes_names_and_drops_loans_when_the_issuer_is_revoked() {
    let l = Loans::new().await;
    let f = &l.f;
    let user = f.user_id(OWNER);
    let alias = "work <label> & data";
    f.seed(&user, alias).await;
    let account = f
        .server
        .engine()
        .accounts(&user)
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.alias == alias)
        .unwrap();
    let response = f
        .http
        .post(format!("{}/v2/anthropic/loans", f.origin))
        .bearer_auth(MACHINE)
        .json(&json!({"account_id":account.account_id, "identity":account.identity, "to":OTHER}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let incoming = page(f, &l.other, "/accounts").await;
    assert!(incoming.contains("claudectl run &#39;alex/work &lt;label&gt; &amp; data&#39;"));
    assert!(!incoming.contains(alias));
    assert!(
        page(f, &l.owner, "/accounts")
            .await
            .contains("1 active loan")
    );
    assert!(
        f.server
            .store()
            .revoke_machine(MACHINE, Some(&user))
            .await
            .unwrap()
    );
    assert!(!page(f, &l.other, "/accounts").await.contains("alex/work"));
    assert!(!page(f, &l.owner, "/accounts").await.contains("Revoke loan"));
}

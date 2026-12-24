//! The borrower is a second process belonging to the same owner. All endpoints are
//! called directly so the server must enforce the boundary even without the CLI.
use super::*;
use reqwest::Method;

const LOANS: &str = "/v2/anthropic/loans";
const END: &str = "/v2/anthropic/loans/end";
const TOKEN: &str = "/v2/anthropic/token";
const ACCOUNTS: &str = "/v2/anthropic/accounts";

async fn lend(f: &Fixture, mac: &str, account: &str, seconds: u64) -> (String, String) {
    let (_, accounts) = f.call(Method::GET, ACCOUNTS, Some(mac), None).await;
    let identity = &accounts
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account_id"] == account)
        .unwrap()["identity"];
    let response = f
        .http
        .post(format!("{}{LOANS}", f.origin))
        .bearer_auth(mac)
        .json(&json!({"account_id":account, "identity":identity, "duration_seconds":seconds}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let result: Value = response.json().await.unwrap();
    assert_eq!(result["loan"]["account_id"], account);
    (
        result["loan"]["id"].as_str().unwrap().into(),
        result["token"].as_str().unwrap().into(),
    )
}

async fn admit(f: &Fixture, mac: &str, alias: &str, admission: &str) -> String {
    let user = devices_user(f, mac).await;
    f.server
        .engine()
        .admit(
            &user,
            alias,
            admission,
            claudectl::server::engine::Grant {
                access_token: "second".into(),
                refresh_token: "second-refresh".into(),
                expires_at: chrono::Utc::now().timestamp_millis() + 3_600_000,
                scopes: vec!["user:inference".into(), "user:profile".into()],
            },
            None,
        )
        .await
        .unwrap()
        .account_id
}

#[tokio::test]
async fn personal_loan_allows_one_account_only_and_no_administration() {
    let f = Fixture::new(None).await;
    let (mac_id, mac) = f.register(AMIR, "mac").await;
    let (_, peer) = f.register(AMIR, "other-machine").await;
    let account = f.migrate(&mac).await;
    let other = admit(&f, &mac, "other", "second-login").await;
    let (id, token) = lend(&f, &mac, &account, 3600).await;
    let job = Some(token.as_str());
    let (code, accounts) = f.call(Method::GET, ACCOUNTS, job, None).await;
    assert_eq!(code, 200);
    assert_eq!(accounts.as_array().unwrap().len(), 1);
    assert_eq!(accounts[0]["account_id"], account);
    let (code, access) = f
        .call(
            Method::POST,
            TOKEN,
            job,
            Some(json!({"account_id":account,"observe":true})),
        )
        .await;
    assert_eq!(code, 200);
    assert_eq!(access["access_token"], "successor");
    assert!(access.get("refresh_token").is_none());
    let usage = |id: &str| format!("/v2/anthropic/usage?account_id={id}&cached=true");
    assert_eq!(
        f.call(Method::GET, &usage(&account), job, None).await.0,
        200
    );
    assert_eq!(f.call(Method::GET, &usage(&other), job, None).await.0, 403);
    assert_eq!(
        f.call(Method::POST, TOKEN, job, Some(json!({"account_id":other})))
            .await
            .0,
        403
    );
    assert_eq!(
        f.call(
            Method::POST,
            TOKEN,
            job,
            Some(json!({"account_id":account,"previous_revision":access["revision"]}))
        )
        .await
        .0,
        403
    );
    for (method, path, body) in [
        (Method::GET, "/v1/devices", None),
        (
            Method::POST,
            "/v1/devices/revoke",
            Some(json!({"id":mac_id})),
        ),
        (Method::GET, LOANS, None),
        (
            Method::POST,
            LOANS,
            Some(json!({"account_id":account,"duration_seconds":60})),
        ),
        (Method::POST, END, Some(json!({"id":id}))),
        (
            Method::POST,
            "/v2/anthropic/login/start",
            Some(json!({"alias":"new","renew":false})),
        ),
        (Method::DELETE, &format!("{ACCOUNTS}/{account}"), None),
    ] {
        assert!(
            matches!(f.call(method, path, job, body).await.0, 401 | 403),
            "{path}"
        );
    }
    let (code, list) = f.call(Method::GET, LOANS, Some(&peer), None).await;
    assert_eq!(code, 200);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], id);
    assert_eq!(list[0]["alias"], "work");
    assert!(!list.to_string().contains(&token));
    assert!(!list.to_string().contains("hash"));
    let (second_id, second) = lend(&f, &mac, &account, 60).await;
    assert_ne!(id, second_id);
    assert_eq!(
        f.call(Method::POST, END, Some(&peer), Some(json!({"id":id})))
            .await
            .0,
        200
    );
    assert_eq!(f.call(Method::GET, "/v1/me", job, None).await.0, 401);
    assert_eq!(
        f.call(
            Method::POST,
            TOKEN,
            job,
            Some(json!({"account_id":account}))
        )
        .await
        .0,
        401
    );
    assert_eq!(
        f.call(Method::GET, "/v1/me", Some(&second), None).await.0,
        200
    );
    assert_eq!(
        f.call(Method::GET, ACCOUNTS, Some(&mac), None)
            .await
            .1
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        f.call(
            Method::POST,
            "/v1/devices/revoke",
            Some(&peer),
            Some(json!({"id":mac_id}))
        )
        .await
        .0,
        204
    );
    assert_eq!(
        f.call(Method::GET, "/v1/me", Some(&second), None).await.0,
        401
    );
    assert_eq!(
        f.call(Method::GET, LOANS, Some(&peer), None).await.1,
        json!([])
    );
}

#[tokio::test]
async fn personal_loan_expires_and_never_follows_a_recreated_alias() {
    let f = Fixture::new(None).await;
    let (_, mac) = f.register(AMIR, "mac").await;
    let account = admit(&f, &mac, "work", "first").await;
    let owner = Some(mac.as_str());
    let identity = json!({"account_uuid":"b","organization_uuid":"o"});
    let changed = json!({"account_id":account, "duration_seconds":60,
        "identity":{"account_uuid":"b","organization_uuid":"other"}});
    assert_eq!(
        f.call(Method::POST, LOANS, owner, Some(changed)).await.0,
        409
    );
    for invalid in [
        json!({"account_id":account,"identity":identity,"duration_seconds":0}),
        json!({"account_id":account,"identity":identity,"duration_seconds":86401}),
        json!({"account_id":account,"identity":identity,"duration_seconds":60,"to":"another@example.com"}),
    ] {
        assert_eq!(
            f.call(Method::POST, LOANS, owner, Some(invalid)).await.0,
            400
        );
    }
    let (_, short) = lend(&f, &mac, &account, 1).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(
        f.call(Method::GET, "/v1/me", Some(&short), None).await.0,
        401
    );
    assert_eq!(f.call(Method::GET, LOANS, owner, None).await.1, json!([]));
    let (_, old) = lend(&f, &mac, &account, 60).await;
    assert_eq!(
        f.call(
            Method::DELETE,
            &format!("{ACCOUNTS}/{account}"),
            owner,
            None
        )
        .await
        .0,
        204
    );
    assert_eq!(admit(&f, &mac, "work", "recreated").await, account);
    assert_eq!(f.call(Method::GET, ACCOUNTS, Some(&old), None).await.0, 401);
    assert_eq!(f.call(Method::GET, LOANS, owner, None).await.1, json!([]));
}

#[tokio::test]
async fn loans_are_private_to_the_enrolled_owner_even_with_multiple_allowed_users() {
    let other = "another@example.com";
    let f = Fixture::with_users(None, None, vec![AMIR.into(), other.into()]).await;
    let (_, mac) = f.register(AMIR, "mac").await;
    let (_, other_machine) = f.register(other, "mac").await;
    let account = f.migrate(&mac).await;
    let (id, token) = lend(&f, &mac, &account, 3600).await;
    let issue = json!({"account_id":account,"identity":{"account_uuid":"a","organization_uuid":"o"},"duration_seconds":60});
    let stranger = Some(other_machine.as_str());
    assert_eq!(
        f.call(Method::GET, LOANS, stranger, None).await.1,
        json!([])
    );
    assert_eq!(
        f.call(Method::POST, LOANS, stranger, Some(issue.clone()))
            .await
            .0,
        404
    );
    assert_eq!(
        f.call(Method::POST, END, stranger, Some(json!({"id":id})))
            .await
            .0,
        404
    );
    let user = devices_user(&f, &mac).await;
    let service =
        claudectl::central::service_account::issue(f.server.store(), &user, &[AMIR.into()])
            .await
            .unwrap();
    assert_eq!(
        f.call(Method::POST, LOANS, Some(&service), Some(issue))
            .await
            .0,
        403
    );
    assert_eq!(
        f.call(Method::GET, LOANS, Some(&service), None).await.0,
        403
    );
    assert_eq!(
        f.call(Method::GET, ACCOUNTS, Some(&token), None).await.0,
        200
    );
    f.server
        .store()
        .set_user_enabled(AMIR, false)
        .await
        .unwrap();
    assert_eq!(
        f.call(Method::GET, ACCOUNTS, Some(&token), None).await.0,
        403
    );
}

#[tokio::test]
async fn ending_a_loan_during_refresh_withholds_the_result_even_across_replicas() {
    let release = Arc::new(Notify::new());
    let f = Fixture::new(Some(release.clone())).await;
    let (_, mac) = f.register(AMIR, "mac").await;
    f.synthetic.token_seconds.store(2, Ordering::SeqCst);
    release.notify_one();
    let account = f.migrate(&mac).await;
    f.synthetic.refresh_started.notified().await;
    let (id, token) = lend(&f, &mac, &account, 60).await;
    // In PostgreSQL mode a different process ends the loan, with no shared memory.
    let (origin, task) = if let Some(url) = &f.database_url {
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
        let (url, handle) = serve(app::router(replica)).await;
        (url, Some(handle))
    } else {
        (f.origin.clone(), None)
    };
    assert_eq!(
        f.http
            .get(format!("{origin}/v1/me"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    tokio::time::sleep(Duration::from_millis(2100)).await;
    f.synthetic.token_seconds.store(3600, Ordering::SeqCst);
    let request = f
        .http
        .post(format!("{}{TOKEN}", f.origin))
        .bearer_auth(&token)
        .json(&json!({"account_id":account,"observe":true}));
    let pending = tokio::spawn(request.send());
    tokio::time::timeout(
        Duration::from_secs(5),
        f.synthetic.refresh_started.notified(),
    )
    .await
    .expect("refresh never started");
    let end = || {
        f.http
            .post(format!("{origin}{END}"))
            .bearer_auth(&mac)
            .json(&json!({"id":id}))
            .send()
    };
    let (first, second) = tokio::join!(end(), end());
    let mut statuses = [
        first.unwrap().status().as_u16(),
        second.unwrap().status().as_u16(),
    ];
    statuses.sort();
    assert_eq!(statuses, [200, 404]);
    release.notify_one();
    let response = pending.await.unwrap().unwrap();
    assert_eq!(response.status(), 401);
    assert!(!response.text().await.unwrap().contains("successor"));
    assert_eq!(
        f.call(
            Method::POST,
            TOKEN,
            Some(&mac),
            Some(json!({"account_id":account}))
        )
        .await
        .0,
        200
    );
    let audit = claudectl::server::audit::read(f.server.store(), &f._root.path().join("key"))
        .await
        .unwrap();
    for operation in ["loan_create", "loan_end"] {
        assert_eq!(
            audit
                .iter()
                .filter(|e| e["operation"] == operation && e["target"] == id)
                .count(),
            1
        );
    }
    assert!(!serde_json::to_string(&audit).unwrap().contains(&token));
    if let Some(task) = task {
        task.abort();
    }
}

//! File loans and grants to a second login. Exercise the HTTP authorization boundary directly.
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
    admit_as(f, mac, alias, admission, "second").await
}

async fn admit_as(f: &Fixture, mac: &str, alias: &str, admission: &str, token: &str) -> String {
    let user = devices_user(f, mac).await;
    f.server
        .engine()
        .admit(
            &user,
            alias,
            admission,
            claudectl::server::engine::Grant {
                access_token: token.into(),
                refresh_token: format!("{token}-refresh"),
                expires_at: chrono::Utc::now().timestamp_millis() + 3_600_000,
                scopes: vec!["user:inference".into(), "user:profile".into()],
            },
            None,
        )
        .await
        .unwrap()
        .account_id
}

const LINK: &str = "/v2/anthropic/loans/link";

async fn link(f: &Fixture, mac: &str, id: &str) {
    let rows = f.call(Method::GET, LOANS, Some(mac), None).await.1;
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["id"] == id)
        .unwrap();
    let choices = row["login"]["choices"].as_array().unwrap();
    assert_eq!(choices.len(), 1);
    let request = json!({"id":id, "selection":choices[0]["selection"]});
    assert_eq!(
        f.call(Method::POST, LINK, Some(mac), Some(request)).await.0,
        200
    );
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
        json!({"account_id":account,"identity":identity,"duration_seconds":u64::MAX}),
        json!({"account_id":account,"identity":identity,"duration_seconds":60,"unknown_option":true}),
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
    end_during_refresh(false).await;
}

#[tokio::test]
async fn returning_a_named_loan_during_refresh_withholds_the_result_across_replicas() {
    end_during_refresh(true).await;
}

async fn end_during_refresh(named: bool) {
    let release = Arc::new(Notify::new());
    let users = vec![AMIR.into(), OTHER.into()];
    let f = Fixture::with_users(Some(release.clone()), None, users.clone()).await;
    let (_, mac) = f.register(AMIR, "mac").await;
    f.synthetic.token_seconds.store(2, Ordering::SeqCst);
    release.notify_one();
    // In both modes the expiring grant must belong to the actual runner.
    let (_, recipient) = f.register(OTHER, "recipient").await;
    let expiring = f.migrate(if named { &recipient } else { &mac }).await;
    f.synthetic.refresh_started.notified().await;
    let account = if named {
        admit(&f, &mac, "team", "owner").await
    } else {
        expiring
    };
    let (id, token, requested) = if named {
        let mut approval = targeted(&account, OTHER);
        approval["identity"]["account_uuid"] = json!("b");
        let (status, body) = f
            .call(Method::POST, LOANS, Some(&mac), Some(approval))
            .await;
        assert_eq!(status, 200);
        let id = body["loan"]["id"].as_str().unwrap();
        link(&f, &recipient, id).await;
        (id.to_owned(), recipient, format!("loan-{id}"))
    } else {
        let (id, token) = lend(&f, &mac, &account, 60).await;
        (id, token, account.clone())
    };
    // In PostgreSQL mode a different process ends the loan, with no shared memory.
    let (origin, task) = if let Some(url) = &f.database_url {
        let replica = app::Server::open(app::Config {
            store: app::StoreConfig::Postgres(url.clone()),
            key: f._root.path().join("key"),
            allowed_users: users,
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
        .json(&json!({"account_id":requested,"observe":true}));
    let pending = tokio::spawn(request.send());
    tokio::time::timeout(
        Duration::from_secs(5),
        f.synthetic.refresh_started.notified(),
    )
    .await
    .expect("refresh never started");
    let end = |who: &str| {
        f.http
            .post(format!("{origin}{END}"))
            .bearer_auth(who)
            .json(&json!({"id":id}))
            .send()
    };
    let (first, second) = tokio::join!(end(&mac), end(if named { &token } else { &mac }));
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

const OTHER: &str = "alternate@example.com";
const THIRD: &str = "third@example.com";

fn targeted(account: &str, to: &str) -> Value {
    json!({"account_id":account, "identity":{"account_uuid":"a","organization_uuid":"o"}, "to":to})
}

#[tokio::test]
async fn named_loans_use_the_other_login_and_never_share_a_bearer() {
    let f = Fixture::with_users(None, None, vec![AMIR.into(), OTHER.into(), THIRD.into()]).await;
    let (_, mac) = f.register(AMIR, "mac").await;
    let (_, second) = f.register(OTHER, "second").await;
    let (_, peer) = f.register(OTHER, "peer").await;
    let (_, stranger) = f.register(THIRD, "stranger").await;
    let owned = f.migrate(&mac).await;
    let own_work = admit(&f, &second, "work", "own").await;
    let other_id = devices_user(&f, &second).await;
    let borrower = Some(second.as_str());
    let owner = Some(mac.as_str());
    let (code, issue) = f
        .call(
            Method::POST,
            LOANS,
            owner,
            Some(targeted(&owned, "ALTERNATE@example.com")),
        )
        .await;
    assert_eq!(code, 200, "{issue}");
    assert!(issue.get("token").is_none());
    let loan = &issue["loan"];
    assert_eq!(loan.get("expires_at"), Some(&Value::Null));
    assert_eq!(loan["to"], OTHER);
    assert_eq!(loan["from"], AMIR);
    assert_eq!(loan["borrowed_as"], "amir/work");
    let id = loan["id"].as_str().unwrap();
    let public_id = format!("loan-{id}");
    let incoming = f.call(Method::GET, LOANS, borrower, None).await.1;
    assert_eq!(incoming[0]["id"], id);
    assert_eq!(incoming[0]["borrowed"], true);
    assert_eq!(f.call(Method::GET, LOANS, owner, None).await.1[0]["id"], id);
    assert_eq!(
        f.call(Method::GET, LOANS, Some(&stranger), None).await.1,
        json!([])
    );
    assert_eq!(
        f.call(Method::GET, ACCOUNTS, Some(&stranger), None).await.1,
        json!([])
    );
    assert_eq!(
        f.call(
            Method::POST,
            TOKEN,
            borrower,
            Some(json!({"account_id":public_id}))
        )
        .await
        .0,
        401
    );
    assert_eq!(
        f.call(
            Method::GET,
            &format!("/v2/anthropic/usage?account_id={public_id}"),
            borrower,
            None
        )
        .await
        .0,
        401
    );
    assert!(
        f.call(Method::GET, LOANS, owner, None).await.1[0]
            .get("login")
            .is_none()
    );
    link(&f, &second, id).await;
    let accounts = f.call(Method::GET, ACCOUNTS, borrower, None).await.1;
    assert_eq!(accounts.as_array().unwrap().len(), 2);
    assert_eq!(accounts[0]["account_id"], own_work);
    assert_eq!(accounts[1]["alias"], "amir/work");
    assert_eq!(accounts[1]["account_id"], public_id);
    assert_eq!(accounts[1]["identity"]["account_uuid"], "b");
    let observe = json!({"account_id":public_id, "observe":true});
    let (code, access) = f
        .call(Method::POST, TOKEN, Some(&peer), Some(observe.clone()))
        .await;
    assert_eq!(code, 200, "{access}");
    assert_eq!(access["access_token"], "second");
    assert_eq!(access["identity"]["account_uuid"], "b");
    assert_eq!(access["account_id"], public_id);
    assert_eq!(access["user_id"], other_id);
    assert!(access.get("refresh_token").is_none());
    let usage = format!("/v2/anthropic/usage?account_id={public_id}&cached=true");
    assert_eq!(f.call(Method::GET, &usage, borrower, None).await.0, 200);
    let service =
        claudectl::central::service_account::issue(f.server.store(), &other_id, &[OTHER.into()])
            .await
            .unwrap();
    assert_eq!(
        f.call(Method::GET, ACCOUNTS, Some(&service), None)
            .await
            .1
            .as_array()
            .unwrap()
            .len(),
        1
    );
    for who in [&stranger, &mac, &service] {
        assert_ne!(
            f.call(Method::POST, TOKEN, Some(who), Some(observe.clone()))
                .await
                .0,
            200
        );
        assert_ne!(f.call(Method::GET, &usage, Some(who), None).await.0, 200);
    }
    assert_eq!(
        f.call(Method::POST, END, Some(&stranger), Some(json!({"id":id})))
            .await
            .0,
        404
    );
    assert_eq!(
        f.call(
            Method::POST,
            TOKEN,
            borrower,
            Some(json!({"account_id":owned}))
        )
        .await
        .0,
        404
    );
    let (code, renewed) = f.call(
        Method::POST,
        TOKEN,
        borrower,
        Some(json!({"account_id":public_id,"previous_revision":access["revision"],"own_login":true})),
    ).await;
    assert_eq!(code, 200, "{renewed}");
    assert_eq!(renewed["identity"], access["identity"]);
    assert_eq!(renewed["user_id"], other_id);
    assert_eq!(renewed["account_id"], public_id);
    assert_eq!(renewed["access_token"], "second-successor");
    assert_ne!(renewed["revision"], access["revision"]);
    assert!(renewed.get("refresh_token").is_none());
    assert_eq!(
        f.call(
            Method::POST,
            LOANS,
            borrower,
            Some(targeted(&public_id, THIRD))
        )
        .await
        .0,
        404
    );
    assert_eq!(
        f.call(
            Method::DELETE,
            &format!("{ACCOUNTS}/{public_id}"),
            borrower,
            None
        )
        .await
        .0,
        404
    );
    assert_eq!(
        f.call(Method::POST, END, borrower, Some(json!({"id":id})))
            .await
            .0,
        200
    );
    assert_ne!(
        f.call(Method::POST, TOKEN, Some(&peer), Some(observe))
            .await
            .0,
        200
    );
    assert_eq!(f.call(Method::GET, LOANS, owner, None).await.1, json!([]));
    assert_eq!(
        f.call(Method::GET, ACCOUNTS, borrower, None)
            .await
            .1
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        f.call(
            Method::POST,
            TOKEN,
            owner,
            Some(json!({"account_id":owned}))
        )
        .await
        .0,
        200
    );
}

#[tokio::test]
async fn loans_have_no_day_or_recipient_cap_and_keep_independent_lifetimes() {
    let f = Fixture::with_users(None, None, vec![AMIR.into(), OTHER.into(), THIRD.into()]).await;
    let (_, mac) = f.register(AMIR, "mac").await;
    let (_, other) = f.register(OTHER, "other").await;
    let (_, third) = f.register(THIRD, "third").await;
    let account = f.migrate(&mac).await;
    let owner = Some(mac.as_str());
    let mut first = targeted(&account, OTHER);
    first["duration_seconds"] = json!(365 * 86400);
    let before = chrono::Utc::now().timestamp_millis();
    let (code, timed) = f.call(Method::POST, LOANS, owner, Some(first)).await;
    assert_eq!(code, 200, "{timed}");
    assert!(timed["loan"]["expires_at"].as_i64().unwrap() >= before + 365 * 86_400_000i64);
    let mut other_request = targeted(&account, &devices_user(&f, &third).await);
    other_request["duration_seconds"] = Value::Null;
    let (code, unlimited) = f
        .call(Method::POST, LOANS, owner, Some(other_request))
        .await;
    assert_eq!(code, 200, "{unlimited}");
    assert_eq!(unlimited["loan"]["to"], THIRD);
    admit(&f, &third, "mine", "third-login").await;
    link(&f, &third, unlimited["loan"]["id"].as_str().unwrap()).await;
    assert_eq!(unlimited["loan"].get("expires_at"), Some(&Value::Null));
    let (file_id, token) = lend(&f, &mac, &account, 86401).await;
    let all = f.call(Method::GET, LOANS, owner, None).await.1;
    assert_eq!(all.as_array().unwrap().len(), 3);
    assert_eq!(all[2]["id"], unlimited["loan"]["id"]);
    assert_eq!(all[0]["id"], file_id);
    assert_eq!(
        f.call(
            Method::POST,
            END,
            owner,
            Some(json!({"id":timed["loan"]["id"]}))
        )
        .await
        .0,
        200
    );
    assert_eq!(
        f.call(Method::GET, ACCOUNTS, Some(&other), None).await.1,
        json!([])
    );
    assert_eq!(
        f.call(Method::GET, ACCOUNTS, Some(&third), None).await.1[1]["alias"],
        "amir/work"
    );
    assert_eq!(
        f.call(Method::GET, ACCOUNTS, Some(&token), None).await.1[0]["alias"],
        "work"
    );
}

#[tokio::test]
async fn lenders_with_the_same_email_publish_distinct_account_names() {
    let f = Fixture::with_users(None, None, vec![AMIR.into(), OTHER.into(), THIRD.into()]).await;
    let (_, first) = f.register(AMIR, "first").await;
    let (_, second) = f.register(THIRD, "second").await;
    let (_, recipient) = f.register(OTHER, "recipient").await;
    // Two different enrollment IDs now report the same company email.
    let second_id = devices_user(&f, &second).await;
    assert!(
        f.server
            .store()
            .record_user(&second_id, AMIR, None)
            .await
            .unwrap()
    );
    let first_account = f.migrate(&first).await;
    let second_account = admit(&f, &second, "work", "second").await;
    admit_as(&f, &recipient, "mine", "recipient", "third").await;
    let mut expected = Vec::new();
    for (machine, account, uuid) in [(&first, first_account, "a"), (&second, second_account, "b")] {
        let mut request = targeted(&account, OTHER);
        request["identity"]["account_uuid"] = json!(uuid);
        let (code, issued) = f
            .call(Method::POST, LOANS, Some(machine), Some(request))
            .await;
        assert_eq!(code, 200, "{issued}");
        let name = format!("{}/work", devices_user(&f, machine).await);
        assert_eq!(issued["loan"]["borrowed_as"], name);
        link(&f, &recipient, issued["loan"]["id"].as_str().unwrap()).await;
        expected.push(name);
    }
    expected.sort();
    let (code, accounts) = f.call(Method::GET, ACCOUNTS, Some(&recipient), None).await;
    assert_eq!(code, 200);
    let aliases: Vec<_> = accounts
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["alias"].as_str().unwrap())
        .collect();
    assert_eq!(aliases[0], "mine");
    assert_eq!(aliases[1..], expected);
}

#[tokio::test]
async fn named_loans_require_a_unique_allowed_login_and_bind_to_its_id() {
    let f = Fixture::with_users(None, None, vec![AMIR.into(), OTHER.into(), THIRD.into()]).await;
    let (_, mac) = f.register(AMIR, "owner").await;
    let (_, outside) = f.register("outside@example.com", "outside").await;
    let (_, second) = f.register(OTHER, "second").await;
    let owned = f.migrate(&mac).await;
    let owner = Some(mac.as_str());
    let issue = |to: &str| f.call(Method::POST, LOANS, owner, Some(targeted(&owned, to)));
    let store = f.server.store();
    // Never infer a recipient or turn an invalid --to into a private credential.
    for unknown in [
        "",
        "other",
        THIRD,
        "outside@example.com",
        &devices_user(&f, &outside).await,
    ] {
        assert_eq!(issue(unknown).await.0, 404);
    }
    assert_eq!(issue(AMIR).await.0, 400);
    store.set_user_enabled(OTHER, false).await.unwrap();
    assert_eq!(issue(OTHER).await.0, 404);
    store.set_user_enabled(OTHER, true).await.unwrap();
    let second_id = devices_user(&f, &second).await;
    let duplicate = "c".repeat(64);
    store.record_user(&duplicate, OTHER, None).await.unwrap();
    assert_eq!(issue(OTHER).await.0, 409);
    assert_eq!(f.call(Method::GET, LOANS, owner, None).await.1, json!([]));
    let (status, result) = issue(&second_id).await;
    assert_eq!(status, 200);
    let id = result["loan"]["id"].as_str().unwrap();
    admit(&f, &second, "mine", "borrower").await;
    link(&f, &second, id).await;
    let access = || {
        f.call(
            Method::POST,
            TOKEN,
            Some(&second),
            Some(json!({"account_id":format!("loan-{id}")})),
        )
    };
    assert_eq!(access().await.0, 200);
    // A second subject with the same email never inherits an existing loan.
    let other_token = "d".repeat(64);
    store
        .add_machine(&claudectl::server::store::Machine {
            id: "other-subject".into(),
            user: duplicate,
            token_hash: claudectl::server::vault::digest(other_token.as_bytes()),
            revoked: false,
            last_seen_at: None,
        })
        .await
        .unwrap();
    assert_eq!(
        f.call(Method::GET, ACCOUNTS, Some(&other_token), None)
            .await
            .1,
        json!([])
    );
    assert_ne!(
        f.call(
            Method::POST,
            TOKEN,
            Some(&other_token),
            Some(json!({"account_id":format!("loan-{id}")}))
        )
        .await
        .0,
        200
    );
    store.set_user_enabled(OTHER, false).await.unwrap();
    assert_eq!(access().await.0, 403);
    // The owner can still revoke while the recipient is disabled.
    assert_eq!(
        f.call(Method::POST, END, owner, Some(json!({"id":id})))
            .await
            .0,
        200
    );
    store.set_user_enabled(OTHER, true).await.unwrap();
    assert_ne!(access().await.0, 200);
}

#[tokio::test]
async fn unlimited_named_loans_follow_neither_recreated_accounts_nor_revoked_machines() {
    let f = Fixture::with_users(None, None, vec![AMIR.into(), OTHER.into()]).await;
    let (issuer, mac) = f.register(AMIR, "issuer").await;
    let (recipient_machine, second) = f.register(OTHER, "second").await;
    let (_, peer) = f.register(OTHER, "peer").await;
    let owner = Some(mac.as_str());
    let recipient = Some(second.as_str());
    let account = f.migrate(&mac).await;
    let issue = || f.call(Method::POST, LOANS, owner, Some(targeted(&account, OTHER)));
    let (status, grant) = issue().await;
    assert_eq!(status, 200);
    admit_as(&f, &second, "mine", "borrower", "third").await;
    link(&f, &second, grant["loan"]["id"].as_str().unwrap()).await;
    let handle = format!("loan-{}", grant["loan"]["id"].as_str().unwrap());
    let catalog = || async {
        let (status, mut accounts) = f.call(Method::GET, ACCOUNTS, Some(&peer), None).await;
        let rows = accounts.as_array_mut().unwrap();
        assert_eq!(rows.remove(0)["alias"], "mine");
        (status, accounts)
    };
    let access = |handle: &str| {
        f.call(
            Method::POST,
            TOKEN,
            Some(&peer),
            Some(json!({"account_id":handle})),
        )
    };
    let store = f.server.store();
    store.set_user_enabled(AMIR, false).await.unwrap();
    assert_eq!(catalog().await.1, json!([]));
    assert_eq!(access(&handle).await.0, 403);
    store.set_user_enabled(AMIR, true).await.unwrap();
    assert_eq!(access(&handle).await.0, 200);
    store
        .revoke_machine(&recipient_machine, None)
        .await
        .unwrap();
    assert_eq!(f.call(Method::GET, ACCOUNTS, recipient, None).await.0, 401);
    assert_eq!(catalog().await.1[0]["account_id"], handle);
    let (status, second_loan) = issue().await;
    assert_eq!(status, 200);
    link(&f, &peer, second_loan["loan"]["id"].as_str().unwrap()).await;
    // Several grants are independently revocable, without duplicating a catalog entry.
    assert_eq!(catalog().await.1.as_array().unwrap().len(), 1);
    assert_eq!(
        f.call(Method::GET, LOANS, owner, None)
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
            END,
            owner,
            Some(json!({"id":second_loan["loan"]["id"]}))
        )
        .await
        .0,
        200
    );
    assert_eq!(access(&handle).await.0, 200);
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
    assert_eq!(catalog().await.1, json!([]));
    assert_ne!(access(&handle).await.0, 200);
    let mut new_grant = targeted(&account, OTHER);
    new_grant["identity"]["account_uuid"] = json!("b");
    let (status, body) = f.call(Method::POST, LOANS, owner, Some(new_grant)).await;
    assert_eq!(status, 200);
    link(&f, &peer, body["loan"]["id"].as_str().unwrap()).await;
    let new_handle = format!("loan-{}", body["loan"]["id"].as_str().unwrap());
    assert_eq!(access(&new_handle).await.0, 200);
    assert_ne!(access(&handle).await.0, 200);
    store.revoke_machine(&issuer, None).await.unwrap();
    assert_ne!(access(&new_handle).await.0, 200);
    assert_eq!(catalog().await.1, json!([]));
}

#[tokio::test]
async fn links_require_a_distinct_own_identity_in_the_same_organization_and_pin_its_incarnation() {
    let f = Fixture::with_users(None, None, vec![AMIR.into(), OTHER.into()]).await;
    let (_, owner) = f.register(AMIR, "owner").await;
    let (_, member) = f.register(OTHER, "member").await;
    let source = f.migrate(&owner).await;
    let (_, issued) = f
        .call(
            Method::POST,
            LOANS,
            Some(&owner),
            Some(targeted(&source, OTHER)),
        )
        .await;
    let id = issued["loan"]["id"].as_str().unwrap();
    let handle = format!("loan-{id}");
    let access = || {
        f.call(
            Method::POST,
            TOKEN,
            Some(&member),
            Some(json!({"account_id":handle})),
        )
    };
    let submit = |who, selection: String| {
        f.call(
            Method::POST,
            LINK,
            Some(who),
            Some(json!({"id":id, "selection":selection})),
        )
    };
    assert_eq!(access().await.0, 401);
    let external = admit_as(&f, &member, "other-org", "outside", "external").await;
    let user = devices_user(&f, &member).await;
    let row = f
        .server
        .store()
        .account(&user, &external)
        .await
        .unwrap()
        .unwrap();
    let choice = format!(
        "{external}.{}",
        claudectl::server::vault::digest(row.incarnation.as_bytes())
    );
    assert_eq!(submit(&member, choice).await.0, 409);
    let list = || f.call(Method::GET, LOANS, Some(&member), None);
    assert_eq!(list().await.1[0]["login"]["choices"], json!([]));
    let own = admit_as(&f, &member, "mine", "personal", "third").await;
    let choice = list().await.1[0]["login"]["choices"][0]["selection"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(submit(&owner, choice.clone()).await.0, 404);
    let (a, b) = tokio::join!(
        submit(&member, choice.clone()),
        submit(&member, choice.clone())
    );
    let mut statuses = [a.0, b.0];
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
    assert_eq!(access().await.1["access_token"], "third");
    assert_eq!(
        f.call(
            Method::DELETE,
            &format!("{ACCOUNTS}/{own}"),
            Some(&member),
            None
        )
        .await
        .0,
        204
    );
    assert_eq!(
        admit_as(&f, &member, "mine", "replacement", "third").await,
        own
    );
    assert_eq!(access().await.0, 401);
    assert_eq!(list().await.1[0]["login"]["state"], "unavailable");
    assert_eq!(submit(&member, choice).await.0, 409);
    assert_eq!(
        f.call(
            Method::GET,
            &format!("/v2/anthropic/usage?account_id={handle}"),
            Some(&member),
            None
        )
        .await
        .0,
        401
    );
}

#[tokio::test]
async fn overlapping_links_to_different_logins_never_silently_pick_one() {
    let f = Fixture::with_users(None, None, vec![AMIR.into(), OTHER.into()]).await;
    let (_, owner) = f.register(AMIR, "owner").await;
    let (_, member) = f.register(OTHER, "member").await;
    let source = f.migrate(&owner).await;
    admit_as(&f, &member, "one", "one", "second").await;
    admit_as(&f, &member, "two", "two", "third").await;
    let loans = || f.call(Method::GET, LOANS, Some(&member), None);
    for name in ["one", "two"] {
        let (code, issued) = f
            .call(
                Method::POST,
                LOANS,
                Some(&owner),
                Some(targeted(&source, OTHER)),
            )
            .await;
        assert_eq!(code, 200);
        let id = &issued["loan"]["id"];
        let rows = loans().await.1;
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["id"] == *id)
            .unwrap();
        let choice = row["login"]["choices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["alias"] == name)
            .unwrap();
        let request = json!({"id":id,"selection":choice["selection"]});
        assert_eq!(
            f.call(Method::POST, LINK, Some(&member), Some(request))
                .await
                .0,
            200
        );
    }
    let rows = loans().await.1;
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .all(|l| l["login"]["state"] == "conflict")
    );
    let catalog = || f.call(Method::GET, ACCOUNTS, Some(&member), None);
    assert_eq!(catalog().await.1.as_array().unwrap().len(), 2);
    let end = json!({"id":rows[0]["id"]});
    assert_eq!(
        f.call(Method::POST, END, Some(&member), Some(end)).await.0,
        200
    );
    let remaining = catalog().await.1;
    assert_eq!(remaining[2]["alias"], "amir/work");
    assert_eq!(remaining[2]["account_id"], rows[1]["account_id"]);
}

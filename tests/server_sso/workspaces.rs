use super::{Fixture, hidden};
use axum::http::StatusCode;
use serde_json::{Value, json};

pub(super) fn grant(access: &str) -> Value {
    json!({
        "access_token":access, "refresh_token":format!("fixture-refresh/{access}"),
        "expires_in":3600, "scope":"user:profile user:inference"
    })
}

enum Surface {
    Machine,
    Dashboard { session: String, csrf: String },
}

impl Surface {
    async fn sign_in(
        &self,
        f: &Fixture,
        alias: &str,
        renewal: Option<&str>,
        access: &str,
    ) -> reqwest::Response {
        let (login, url) = match self {
            Self::Machine => {
                let start = f
                    .http
                    .post(format!("{}/v2/anthropic/login/start", f.origin))
                    .bearer_auth("test-machine")
                    .json(&json!({"alias":alias,"renew":renewal.is_some()}))
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap();
                (
                    start["id"].as_str().unwrap().to_owned(),
                    start["authorize_url"].as_str().unwrap().to_owned(),
                )
            }
            Self::Dashboard { session, csrf } => {
                let (path, field) = match renewal {
                    Some(account) => ("/accounts/renew", ("account", account)),
                    None => ("/accounts/add", ("alias", alias)),
                };
                let page = f
                    .post_form(path, session, Some(&f.origin), &[("csrf", csrf), field])
                    .await
                    .error_for_status()
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                let href = page
                    .split_once("href=\"https://")
                    .unwrap()
                    .1
                    .split('"')
                    .next()
                    .unwrap();
                (
                    hidden(&page, "login"),
                    format!("https://{}", href.replace("&amp;", "&")),
                )
            }
        };
        let url = reqwest::Url::parse(&url).unwrap();
        let state = url.query_pairs().find(|(key, _)| key == "state").unwrap().1;
        let code = format!("example#{state}");
        *f.issuer.claude_exchange.lock().unwrap() = Some((StatusCode::OK, grant(access)));
        match self {
            Self::Machine => f
                .http
                .post(format!("{}/v2/anthropic/login/complete", f.origin))
                .bearer_auth("test-machine")
                .json(&json!({"id":login,"code":code}))
                .send()
                .await
                .unwrap(),
            Self::Dashboard { session, csrf } => {
                f.post_form(
                    "/accounts/login",
                    session,
                    Some(&f.origin),
                    &[("csrf", csrf), ("login", &login), ("code", &code)],
                )
                .await
            }
        }
    }

    fn success(&self) -> StatusCode {
        match self {
            Self::Machine => StatusCode::OK,
            Self::Dashboard { .. } => StatusCode::SEE_OTHER,
        }
    }
}

#[tokio::test]
async fn cli_and_dashboard_manage_two_workspaces_of_one_account_independently() {
    for browser in [false, true] {
        let f = Fixture::new().await;
        let user = f.user_id(&f.allowed_email);
        let session = f.session(&f.allowed_email).await;
        f.machine(&user, "test-machine").await;
        let surface = if browser {
            let add = f
                .get("/accounts/add", Some(&session))
                .await
                .text()
                .await
                .unwrap();
            assert!(
                add.contains("same email") && add.contains("personal") && add.contains("workspace"),
                "the add page must explain workspace selection"
            );
            Surface::Dashboard {
                session,
                csrf: hidden(&add, "csrf"),
            }
        } else {
            Surface::Machine
        };
        let account = claudectl::server::vault::secret();
        let engine = f.server.engine();
        let mut enrolled = Vec::new();
        for (alias, plan, used) in [("work", "claude_team", 17), ("personal", "claude_pro", 43)] {
            let profile = json!({
                "account":{"uuid":account, "email":"member@example.org"},
                "organization":{"uuid":claudectl::server::vault::secret(), "organization_type":plan}
            });
            for stage in ["initial", "renewed", "renewed/rotated"] {
                f.issuer
                    .workspaces
                    .lock()
                    .unwrap()
                    .insert(format!("{alias}/{stage}"), (profile.clone(), used));
            }
            let added = surface
                .sign_in(&f, alias, None, &format!("{alias}/initial"))
                .await;
            assert_eq!(added.status(), surface.success());
            enrolled.push((alias, f.account_id(&user, alias).await.unwrap(), used));
        }
        let duplicate = surface.sign_in(&f, "another", None, "work/initial").await;
        if browser {
            assert_eq!(duplicate.status(), StatusCode::BAD_REQUEST);
            let page = duplicate.text().await.unwrap();
            assert!(page.contains("choose the other workspace or account"));
            assert!(page.contains(r#"href="/accounts">Back to accounts"#));
            assert!(!page.contains("Sign in with Google"));
        } else {
            assert_eq!(duplicate.status(), StatusCode::CONFLICT);
            assert_eq!(
                duplicate.json::<Value>().await.unwrap()["error"],
                "login_identity_already_exists"
            );
        }
        assert_eq!(engine.accounts(&user).await.unwrap().len(), 2);

        for (alias, id, used) in &enrolled {
            let wrong = if *alias == "work" { "personal" } else { "work" };
            let refused = surface
                .sign_in(&f, alias, Some(id), &format!("{wrong}/initial"))
                .await;
            assert!(refused.status().is_client_error());
            let old = engine.acquire(&user, id, None).await.unwrap();
            assert!(old.access_token == format!("{alias}/initial"));
            let renewed = surface
                .sign_in(&f, alias, Some(id), &format!("{alias}/renewed"))
                .await;
            assert_eq!(renewed.status(), surface.success());
            let current = engine.acquire(&user, id, None).await.unwrap();
            assert!(current.access_token == format!("{alias}/renewed"));
            let rotated = engine
                .acquire(&user, id, Some(&current.revision))
                .await
                .unwrap();
            assert!(rotated.access_token == format!("{alias}/renewed/rotated"));
            let usage = engine.usage(&user, id, false).await.unwrap().data.unwrap();
            assert_eq!(
                usage["five_hour"]["utilization"].as_f64(),
                Some(f64::from(*used))
            );
        }
        for (alias, id, used) in &enrolled {
            assert!(
                engine.acquire(&user, id, None).await.unwrap().access_token
                    == format!("{alias}/renewed/rotated")
            );
            let cached = engine.usage(&user, id, true).await.unwrap().data.unwrap();
            assert_eq!(
                cached["five_hour"]["utilization"].as_f64(),
                Some(f64::from(*used))
            );
        }
    }
}

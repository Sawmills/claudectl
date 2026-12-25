//! New Workspace members sign in under their own OIDC subject. No real accounts.
use super::{Fixture, Token, app, approval, set_cookie};
use claudectl::server::testing;

pub(super) fn workspace(show_loans: bool) -> app::Workspace {
    app::Workspace {
        domain: "sawmills.ai".into(),
        show_loans,
    }
}

const MEMBER: &str = "new.member@sawmills.ai";

#[tokio::test]
async fn workspace_sign_in_needs_verified_exact_membership_in_both_flows() {
    let database = testing::fresh_database().await.unwrap();
    let f = Fixture::with_access(database, &[], Some(workspace(true))).await;
    for (email, hd, verified) in [
        (MEMBER, None, true),
        (MEMBER, Some("other.ai"), true),
        (MEMBER, Some("sawmills.ai"), false),
        ("somebody@sub.sawmills.ai", Some("sawmills.ai"), true),
        ("somebody@notsawmills.ai", Some("sawmills.ai"), true),
        ("somebody@sawmills.ai.example", Some("sawmills.ai"), true),
    ] {
        let token = || Token {
            verified,
            ..Token::new(email, hd)
        };
        let response = f.dashboard_callback(token(), None).await;
        assert_eq!(response.status(), 403);
        assert!(set_cookie(&response, "claudectl-session").is_none());
        let (code, body) = f.callback(token()).await;
        assert_eq!(code, 403);
        assert!(approval(&body).is_none());
    }
    assert_eq!(f.users().await, 0);
    let (code, body) = f.callback(Token::new(MEMBER, Some("SAWMILLS.AI"))).await;
    assert_eq!(code, 200);
    let approved = f
        .http
        .post(format!("{}/auth/approve", f.origin))
        .form(&[("approval", approval(&body).unwrap())])
        .send()
        .await
        .unwrap();
    assert_eq!(approved.status(), 200);
    let session = f.session(MEMBER).await;
    assert_eq!(f.users().await, 1);
    assert_eq!(f.get("/accounts", Some(&session)).await.status(), 200);
    let id = f.user_id(MEMBER);
    assert_eq!(f.server.store().machines(&id).await.unwrap().len(), 1);
    f.machine(&id, "workspace-machine").await;
    let me = |token: &str| {
        f.http
            .get(format!("{}/v1/me", f.origin))
            .bearer_auth(token)
            .send()
    };
    assert_eq!(me("workspace-machine").await.unwrap().status(), 200);
    let (_, manual) = app::register(f.server.store(), "operator@sawmills.ai", "manual")
        .await
        .unwrap();
    assert_eq!(me(&manual).await.unwrap().status(), 403);
    f.machine(&id, "shared-service-account").await;
    assert_eq!(me("shared-service-account").await.unwrap().status(), 403);
    app::set_user(f.server.store(), MEMBER, false)
        .await
        .unwrap();
    assert_eq!(f.get("/accounts", Some(&session)).await.status(), 403);
    assert_eq!(me("workspace-machine").await.unwrap().status(), 403);
    assert_eq!(
        f.dashboard_callback(Token::new(MEMBER, Some("sawmills.ai")), None)
            .await
            .status(),
        403
    );
}

#[tokio::test]
async fn an_exact_allowlist_still_restricts_users_in_the_same_workspace() {
    let f = Fixture::new().await;
    let response = f
        .dashboard_callback(Token::new(MEMBER, Some("sawmills.ai")), None)
        .await;
    assert_eq!(response.status(), 403);
    assert_eq!(f.users().await, 0);
}

use super::{Fixture, hidden, workspace_access::workspace};
use claudectl::server::testing;
use serde_json::{Value, json};

const OWNER: &str = "alex@sawmills.ai";
const MEMBER: &str = "dev@sawmills.ai";
const THIRD: &str = "observer@sawmills.ai";
const CHANGE: &str = "/accounts/offers";
const CATALOG: &str = "/accounts";

struct Person {
    cookie: String,
    csrf: String,
}
impl Person {
    async fn new(f: &Fixture, email: &str) -> Self {
        let cookie = f.session(email).await;
        let page = f
            .get("/accounts/add", Some(&cookie))
            .await
            .text()
            .await
            .unwrap();
        Self {
            cookie,
            csrf: hidden(&page, "csrf"),
        }
    }

    async fn page(&self, f: &Fixture, path: &str) -> String {
        let response = f.get(path, Some(&self.cookie)).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "no-store");
        response.text().await.unwrap()
    }
    async fn change(
        &self,
        f: &Fixture,
        action: &str,
        target: &str,
        extra: Option<(&str, &str)>,
    ) -> u16 {
        let mut fields = vec![
            ("csrf", self.csrf.as_str()),
            ("action", action),
            ("target", target),
        ];
        fields.extend(extra);
        f.post_form(CHANGE, &self.cookie, Some(&f.origin), &fields)
            .await
            .status()
            .as_u16()
    }
}

async fn setup(visible: bool) -> (Fixture, Person, Person, String) {
    setup_with_database(visible, testing::fresh_database().await.unwrap()).await
}

async fn setup_with_database(
    visible: bool,
    database: Option<String>,
) -> (Fixture, Person, Person, String) {
    let f = Fixture::with_access(database, &[], Some(workspace(visible))).await;
    let owner = Person::new(&f, OWNER).await;
    let member = Person::new(&f, MEMBER).await;
    let user = f.user_id(OWNER);
    f.seed(&user, "alpha").await;
    f.seed(&user, "unlisted").await;
    let id = f.account_id(&user, "alpha").await.unwrap();
    (f, owner, member, id)
}

#[tokio::test]
async fn workspace_offer_requests_are_scoped_and_create_no_credentials_or_accounts() {
    let (f, owner, member, account) = setup(true).await;
    let third = Person::new(&f, THIRD).await;
    let manage = format!("/accounts/manage?account={account}");
    let before = member.page(&f, CATALOG).await;
    assert!(!before.contains("alpha"));
    let page = owner.page(&f, &manage).await;
    assert!(page.contains("Open for requests"));
    let version = hidden(&page, "version");
    let opening = Some(("version", version.as_str()));
    assert_eq!(member.change(&f, "open", &account, opening).await, 404);
    assert_eq!(owner.change(&f, "open", &account, opening).await, 303);
    assert_eq!(owner.change(&f, "open", &account, opening).await, 409);
    let catalog = member.page(&f, CATALOG).await;
    assert!(
        catalog.contains("Request access")
            && catalog.contains(OWNER)
            && catalog.contains(">alpha<")
    );
    for s in [
        "unlisted",
        "token-alpha",
        "refresh-alpha",
        &account,
        &f.user_id(OWNER),
        "Return loan",
        "Revoke loan",
    ] {
        assert!(!catalog.contains(s), "unexpected data in offer");
    }
    let id = hidden(&catalog, "target");
    assert_eq!(owner.change(&f, "request", &id, None).await, 404);
    assert_eq!(member.change(&f, "close", &id, None).await, 404);
    let (a, b) = tokio::join!(
        member.change(&f, "request", &id, None),
        member.change(&f, "request", &id, None)
    );
    let mut results = [a, b];
    results.sort();
    assert_eq!(results, [303, 409]);
    let member_view = member.page(&f, CATALOG).await;
    assert!(member_view.contains("Requested") && member_view.contains("Withdraw"));
    let inbox = owner.page(&f, CATALOG).await;
    assert!(inbox.contains("1 pending request") && inbox.contains(MEMBER));
    assert!(!inbox.contains("Mark handled"));
    let request = hidden(&inbox, "request");
    let request_id = Some(("request", request.as_str()));
    let third_view = third.page(&f, CATALOG).await;
    assert!(!third_view.contains(MEMBER) && !third_view.contains(&request));
    for action in ["withdraw", "decline"] {
        assert_eq!(third.change(&f, action, &id, request_id).await, 404);
    }
    assert_eq!(member.change(&f, "decline", &id, request_id).await, 404);
    assert_eq!(owner.change(&f, "decline", &id, request_id).await, 303);
    assert_eq!(owner.change(&f, "decline", &id, request_id).await, 404);
    assert!(member.page(&f, CATALOG).await.contains("Declined"));
    assert!(
        f.server
            .engine()
            .accounts(&f.user_id(MEMBER))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        f.server
            .store()
            .machines(&f.user_id(MEMBER))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(member.change(&f, "withdraw", &id, request_id).await, 303);
    assert_eq!(member.change(&f, "request", &id, None).await, 303);
    let second = hidden(&owner.page(&f, CATALOG).await, "request");
    assert_ne!(request, second);
    assert_eq!(member.change(&f, "withdraw", &id, request_id).await, 404);
    assert_eq!(
        owner
            .change(&f, "decline", &id, Some(("request", &second)))
            .await,
        303
    );
    assert!(member.page(&f, CATALOG).await.contains("Declined"));
    assert_eq!(owner.change(&f, "close", &id, None).await, 303);
    assert!(!member.page(&f, CATALOG).await.contains(OWNER));
    assert_eq!(owner.change(&f, "open", &account, opening).await, 409);
    let new_version = hidden(&owner.page(&f, &manage).await, "version");
    assert_eq!(
        owner
            .change(&f, "open", &account, Some(("version", &new_version)))
            .await,
        303
    );
    assert_eq!(member.change(&f, "request", &id, None).await, 404);
    assert_eq!(owner.change(&f, "close", &id, None).await, 404);
    let new_id = hidden(&member.page(&f, CATALOG).await, "target");
    assert_ne!(id, new_id);
    let logs = f.audit_lines().await;
    assert_eq!(
        logs.iter()
            .filter(|l| l["operation"] == "access_requested")
            .count(),
        2
    );
    assert!(!logs.iter().any(|l| l["operation"] == "loan_create"));
    assert!(logs.iter().any(
        |l| l["operation"] == "request_declined" && l["actor"] == format!("dashboard:{OWNER}")
    ));
    assert!(
        member
            .page(&f, CATALOG)
            .await
            .contains("No active workspace loans")
    );
    let store = f.server.store();
    store.set_user_enabled(OWNER, false).await.unwrap();
    assert!(!member.page(&f, CATALOG).await.contains(OWNER));
    assert_eq!(member.change(&f, "request", &new_id, None).await, 404);
    store.set_user_enabled(OWNER, true).await.unwrap();
    let owner_id = f.user_id(OWNER);
    assert!(store.delete(&owner_id, &account).await.unwrap());
    f.server
        .engine()
        .admit(
            &owner_id,
            "alpha",
            "replacement",
            claudectl::server::engine::Grant {
                access_token: "replacement-token".into(),
                refresh_token: "replacement-refresh".into(),
                expires_at: chrono::Utc::now().timestamp_millis() + 3_600_000,
                scopes: vec!["user:inference".into(), "user:profile".into()],
            },
            None,
        )
        .await
        .unwrap();
    assert!(!member.page(&f, CATALOG).await.contains(OWNER));
    assert_eq!(member.change(&f, "request", &new_id, None).await, 404);
}

#[tokio::test]
async fn workspace_offer_changes_require_opt_in_same_origin_and_the_current_session() {
    for visible in [false, true] {
        let (f, owner, member, account) = setup(visible).await;
        let manage = owner
            .page(&f, &format!("/accounts/manage?account={account}"))
            .await;
        assert_eq!(manage.contains("Open for requests"), visible);
        if !visible {
            assert_eq!(owner.change(&f, "open", &account, None).await, 404);
            assert!(!member.page(&f, CATALOG).await.contains(r#"id="offers""#));
            continue;
        }
        let version = hidden(&manage, "version");
        for (csrf, origin) in [
            (member.csrf.as_str(), Some(f.origin.as_str())),
            (&owner.csrf, Some("https://other.example")),
            (&owner.csrf, None),
        ] {
            let response = f
                .post_form(
                    CHANGE,
                    &owner.cookie,
                    origin,
                    &[
                        ("csrf", csrf),
                        ("action", "open"),
                        ("target", &account),
                        ("version", &version),
                    ],
                )
                .await;
            assert_eq!(response.status(), 403);
        }
        assert!(!member.page(&f, CATALOG).await.contains(OWNER));
    }
}

const ISSUER: &str = "issuer-laptop";
const BORROWER: &str = "borrower-laptop";

struct Requested {
    f: Fixture,
    owner: Person,
    member: Person,
    offer: String,
    request: String,
}

impl Requested {
    async fn new() -> Self {
        Self::with_database(testing::fresh_database().await.unwrap()).await
    }

    async fn with_database(database: Option<String>) -> Self {
        let (f, owner, member, account) = setup_with_database(true, database).await;
        f.machine(&f.user_id(OWNER), ISSUER).await;
        f.machine(&f.user_id(MEMBER), BORROWER).await;
        let manage = owner
            .page(&f, &format!("/accounts/manage?account={account}"))
            .await;
        let version = hidden(&manage, "version");
        assert_eq!(
            owner
                .change(&f, "open", &account, Some(("version", &version)))
                .await,
            303
        );
        let offer = hidden(&member.page(&f, CATALOG).await, "target");
        assert_eq!(member.change(&f, "request", &offer, None).await, 303);
        let inbox = owner.page(&f, CATALOG).await;
        let request = hidden(&inbox, "request");
        assert!(inbox.contains(&format!(
            r#"href="/accounts/loans/new?offer={offer}&amp;request={request}">Lend account"#
        )));
        Self {
            f,
            owner,
            member,
            offer,
            request,
        }
    }

    fn path(&self) -> String {
        format!(
            "/accounts/loans/new?offer={}&request={}",
            self.offer, self.request
        )
    }

    async fn review_as(
        &self,
        person: &Person,
        machine: &str,
        extra: Option<(&str, &str)>,
    ) -> reqwest::Response {
        let mut fields = vec![
            ("csrf", person.csrf.as_str()),
            ("kind", "login"),
            ("offer", &self.offer),
            ("request", &self.request),
            ("machine", machine),
            ("duration", "2h"),
        ];
        fields.extend(extra);
        self.f
            .post_form(
                "/accounts/loans/review",
                &person.cookie,
                Some(&self.f.origin),
                &fields,
            )
            .await
    }

    async fn review(&self) -> String {
        let response = self.review_as(&self.owner, ISSUER, None).await;
        assert_eq!(response.status(), 200);
        let body = response.text().await.unwrap();
        assert!(body.contains("alpha") && body.contains("2h") && body.contains(MEMBER));
        assert!(!body.contains("unlisted") && !body.contains("download file"));
        hidden(&body, "id")
    }

    async fn confirm(&self, id: &str) -> u16 {
        self.f
            .post_form(
                "/accounts/loans/create",
                &self.owner.cookie,
                Some(&self.f.origin),
                &[("csrf", &self.owner.csrf), ("id", id)],
            )
            .await
            .status()
            .as_u16()
    }

    async fn catalog(&self) -> Vec<Value> {
        self.f
            .http
            .get(format!("{}/v2/anthropic/accounts", self.f.origin))
            .bearer_auth(BORROWER)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn access(&self, id: &str) -> reqwest::Response {
        self.f
            .http
            .post(format!("{}/v2/anthropic/token", self.f.origin))
            .bearer_auth(BORROWER)
            .json(&json!({"account_id": id, "observe":true}))
            .send()
            .await
            .unwrap()
    }

    async fn approve(&self) -> String {
        let review = self.review().await;
        assert_eq!(self.confirm(&review).await, 303);
        assert!(self.catalog().await.is_empty());
        let pending = self.member.page(&self.f, CATALOG).await;
        assert!(
            pending.contains("Add your login") && !pending.contains("claudectl run alex/alpha")
        );
        self.f.seed(&self.f.user_id(MEMBER), "mine").await;
        let html = self.member.page(&self.f, CATALOG).await;
        let form = html
            .split_once(r#"action="/accounts/loans/link""#)
            .unwrap()
            .1;
        let id = hidden(form, "id");
        let choice = form
            .split_once(r#"<option value=""#)
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        let submit = async |person: &Person, origin: Option<&str>| {
            let fields = [
                ("csrf", person.csrf.as_str()),
                ("id", &id),
                ("selection", choice),
            ];
            self.f
                .post_form("/accounts/loans/link", &person.cookie, origin, &fields)
                .await
                .status()
        };
        assert_eq!(submit(&self.member, None).await, 403);
        assert_eq!(submit(&self.owner, Some(&self.f.origin)).await, 404);
        assert_eq!(submit(&self.member, Some(&self.f.origin)).await, 303);
        assert_eq!(submit(&self.member, Some(&self.f.origin)).await, 409);
        let accounts = self.catalog().await;
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0]["alias"], "mine");
        assert_eq!(accounts[1]["alias"], "alex/alpha");
        assert_eq!(accounts[0]["identity"], accounts[1]["identity"]);
        assert_eq!(
            self.f
                .audit_lines()
                .await
                .iter()
                .filter(|e| e["operation"] == "loan_link")
                .count(),
            1
        );
        accounts[1]["account_id"].as_str().unwrap().to_owned()
    }
}

// Inspect durable rows, including the consumed markers hidden from both dashboards.
async fn request_rows(r: &Requested, database: Option<&str>) -> Value {
    if let Some(url) = database {
        let (sql, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        let row = sql
            .query_one(
                "SELECT json_object_agg(requester, json_build_object(
               'id', request_id, 'created', created, 'status', status,
               'consumed', consumed_at IS NOT NULL))::text
             FROM workspace_offer_requests WHERE offer_id = $1",
                &[&r.offer],
            )
            .await
            .unwrap();
        serde_json::from_str(row.get(0)).unwrap()
    } else {
        let root = r.f._root.path();
        let tables: Value =
            claudectl::server::vault::unseal(&root.join("state/state.enc"), &root.join("key"))
                .unwrap();
        tables["offer_requests"][&r.offer].clone()
    }
}

#[tokio::test]
async fn workspace_offer_bounds_active_and_withdrawn_rows_and_consumes_all_on_close() {
    let database = testing::fresh_database().await.unwrap();
    let r = Requested::with_database(database.clone()).await;
    let f = &r.f;
    let rows = || request_rows(&r, database.as_deref());
    let account = f.account_id(&f.user_id(OWNER), "alpha").await.unwrap();
    let listing = || f.server.store().enrollment("workspace_offer", &account, 0);
    let first = listing().await.unwrap().unwrap();
    let member = f.user_id(MEMBER);
    let initial = rows().await;
    assert_eq!(initial[&member]["id"], r.request);
    assert_eq!(initial[&member]["status"], "pending");
    assert!(initial[&member]["created"].as_i64().unwrap() > 0);
    assert_eq!(initial[&member]["consumed"], false);

    // One request already exists. Race two distinct subjects for slot 64.
    for i in 1..63 {
        let person = Person::new(f, &format!("member{i}@sawmills.ai")).await;
        assert_eq!(person.change(f, "request", &r.offer, None).await, 303);
    }
    let a = Person::new(f, THIRD).await;
    let b = Person::new(f, "last@sawmills.ai").await;
    let (one, two) = tokio::join!(
        a.change(f, "request", &r.offer, None),
        b.change(f, "request", &r.offer, None)
    );
    let mut results = [one, two];
    results.sort();
    assert_eq!(results, [303, 409]);
    assert_eq!(listing().await.unwrap().unwrap(), first);

    assert_eq!(
        r.member
            .change(f, "withdraw", &r.offer, Some(("request", &r.request)))
            .await,
        303
    );
    assert_eq!(rows().await[&member]["consumed"], true);
    let waiting = if one == 409 { &a } else { &b };
    assert_eq!(waiting.change(f, "request", &r.offer, None).await, 303);
    let full = rows().await;
    assert_eq!(full.as_object().unwrap().len(), 64);
    assert!(full.get(&member).is_none());
    assert!(
        full.as_object()
            .unwrap()
            .values()
            .all(|r| r["consumed"] == false)
    );
    assert_eq!(r.member.change(f, "request", &r.offer, None).await, 409);

    assert_eq!(r.owner.change(f, "close", &r.offer, None).await, 303);
    let closed = listing().await.unwrap().unwrap();
    assert!(closed.consumed && closed.sealed.is_empty());
    assert_eq!(closed.lookup.as_ref(), Some(&r.offer));
    let retired = rows().await;
    assert_eq!(retired.as_object().unwrap().len(), 64);
    assert!(
        retired
            .as_object()
            .unwrap()
            .values()
            .all(|r| r["consumed"] == true)
    );
}

#[tokio::test]
async fn workspace_owner_reviews_only_the_requested_account_and_member() {
    let r = Requested::new().await;
    let form = r.owner.page(&r.f, &r.path()).await;

    r.review().await;

    assert!(form.contains(MEMBER) && form.contains("alpha") && form.contains(ISSUER));
    assert!(!form.contains(BORROWER) && !form.contains("unlisted") && !form.contains("Job file"));
    assert!(r.catalog().await.is_empty());
}

#[tokio::test]
async fn workspace_approval_gives_the_borrower_access_on_their_own_machine() {
    let r = Requested::new().await;
    let id = r.approve().await;

    let reply = r
        .access(&id)
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let page = r.member.page(&r.f, CATALOG).await;

    assert_eq!(reply["access_token"], "token-mine");
    assert_eq!(reply["identity"]["account_uuid"], "acct-token-mine");
    assert_eq!(reply["user_id"], r.f.user_id(MEMBER));
    assert_eq!(reply["account_id"], id);
    assert!(
        reply.get("refresh_token").is_none()
            && page.contains("Last request approved")
            && page.contains("claudectl run alex/alpha")
    );
}

#[tokio::test]
async fn workspace_approval_is_a_past_reply_after_the_owner_ends_the_loan() {
    let r = Requested::new().await;
    let id = r.approve().await;
    let loan = id.strip_prefix("loan-").unwrap();
    let ended =
        r.f.post_form(
            "/accounts/loans/end",
            &r.owner.cookie,
            Some(&r.f.origin),
            &[("csrf", &r.owner.csrf), ("id", loan)],
        )
        .await;
    assert_eq!(ended.status(), 303);

    let page = r.member.page(&r.f, CATALOG).await;
    assert!(page.contains("No active loans") && !page.contains("claudectl run alex/alpha"));
    assert!(page.contains("Last request approved") && !page.contains("Loan approved"));
    assert!(page.contains(r##"<a href="#loans">Your loans</a> for current access"##));
    assert!(page.contains("Dismiss reply") && !page.contains("Request access"));

    assert_eq!(
        r.member
            .change(&r.f, "withdraw", &r.offer, Some(("request", &r.request)))
            .await,
        303
    );
    let page = r.member.page(&r.f, CATALOG).await;
    assert!(page.contains("Request access") && !page.contains("Last request approved"));
}

#[tokio::test]
async fn workspace_closing_the_offer_keeps_the_loan_until_the_borrower_returns_it() {
    let r = Requested::new().await;
    let id = r.approve().await;
    let loan = id.strip_prefix("loan-").unwrap();
    assert_eq!(r.owner.change(&r.f, "close", &r.offer, None).await, 303);
    assert_eq!(r.access(&id).await.status(), 200);

    let response =
        r.f.post_form(
            "/accounts/loans/end",
            &r.member.cookie,
            Some(&r.f.origin),
            &[("csrf", &r.member.csrf), ("id", loan)],
        )
        .await;

    assert_eq!(response.status(), 303);
    assert_eq!(r.access(&id).await.status(), 401);
    let remaining = r.catalog().await;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["alias"], "mine");
}

#[tokio::test]
async fn workspace_two_reviews_of_one_request_can_create_only_one_loan() {
    let r = Requested::new().await;
    let (a, b) = (r.review().await, r.review().await);

    let (first, second) = tokio::join!(r.confirm(&a), r.confirm(&b));
    let mut codes = [first, second];
    codes.sort();
    let log = r.f.audit_lines().await;

    assert_eq!(codes, [303, 409]);
    assert_eq!(
        log.iter()
            .filter(|l| l["operation"] == "loan_create")
            .count(),
        1
    );
    assert_eq!(
        log.iter()
            .filter(|l| l["operation"] == "request_approved" && l["target"] == r.request)
            .count(),
        1
    );
}

#[tokio::test]
async fn workspace_withdrawal_invalidates_the_review_even_after_a_new_request() {
    let r = Requested::new().await;
    let review = r.review().await;
    assert_eq!(
        r.member
            .change(&r.f, "withdraw", &r.offer, Some(("request", &r.request)))
            .await,
        303
    );
    assert_eq!(r.member.change(&r.f, "request", &r.offer, None).await, 303);

    let result = r.confirm(&review).await;

    assert_eq!(result, 409);
    assert!(r.catalog().await.is_empty());
}

#[tokio::test]
async fn workspace_requester_cannot_approve_their_own_request() {
    let r = Requested::new().await;

    let form = r.f.get(&r.path(), Some(&r.member.cookie)).await;
    let review = r.review_as(&r.member, BORROWER, None).await;

    assert_eq!(form.status(), 404);
    assert_eq!(review.status(), 404);
    assert!(r.catalog().await.is_empty());
}

#[tokio::test]
async fn workspace_request_approval_has_a_fixed_destination_and_an_owned_machine() {
    let r = Requested::new().await;

    let changed_recipient = r.review_as(&r.owner, ISSUER, Some(("to", THIRD))).await;
    let changed_account = r
        .review_as(&r.owner, ISSUER, Some(("account", "unlisted")))
        .await;
    let foreign_machine = r.review_as(&r.owner, BORROWER, None).await;

    assert_eq!(changed_recipient.status(), 400);
    assert_eq!(changed_account.status(), 400);
    assert_eq!(foreign_machine.status(), 403);
}

#[tokio::test]
async fn workspace_renamed_requester_gets_a_current_label_and_needs_a_new_review() {
    let r = Requested::new().await;
    let review = r.review().await;
    let user = r.f.user_id(MEMBER);
    r.f.server
        .store()
        .record_user(
            &user,
            "renamed@sawmills.ai",
            Some(&format!("{}|sawmills.ai", r.f.issuer.origin)),
        )
        .await
        .unwrap();

    let inbox = r.owner.page(&r.f, CATALOG).await;

    assert!(inbox.contains("renamed@sawmills.ai") && !inbox.contains(MEMBER));
    assert_eq!(r.confirm(&review).await, 409);
    assert!(r.catalog().await.is_empty());
}

#[tokio::test]
async fn workspace_disabling_the_requester_stops_approval_and_hides_the_request() {
    let r = Requested::new().await;
    let review = r.review().await;
    r.f.server
        .store()
        .set_user_enabled(MEMBER, false)
        .await
        .unwrap();

    let inbox = r.owner.page(&r.f, CATALOG).await;

    assert!(!inbox.contains(MEMBER));
    assert_eq!(r.confirm(&review).await, 404);
    assert!(
        !r.f.audit_lines()
            .await
            .iter()
            .any(|l| l["operation"] == "loan_create")
    );
}

#[tokio::test]
async fn workspace_a_declined_request_cannot_be_approved_from_an_old_review() {
    let r = Requested::new().await;
    let review = r.review().await;

    let decline = r
        .owner
        .change(&r.f, "decline", &r.offer, Some(("request", &r.request)))
        .await;

    assert_eq!(decline, 303);
    assert_eq!(r.confirm(&review).await, 409);
    assert!(r.catalog().await.is_empty());
}

#[tokio::test]
async fn workspace_closing_an_offer_cancels_pending_reviews() {
    let r = Requested::new().await;
    let review = r.review().await;

    let close = r.owner.change(&r.f, "close", &r.offer, None).await;

    assert_eq!(close, 303);
    assert_eq!(r.confirm(&review).await, 404);
    assert!(r.catalog().await.is_empty());
}

#[tokio::test]
async fn workspace_postgres_a_failed_loan_insert_rolls_back_approval_and_audit() {
    let Some(url) = testing::fresh_database().await.unwrap() else {
        return;
    };
    let (sql, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let r = Requested::with_database(Some(url)).await;
    let review = r.review().await;
    // Fail the insert after the pending request and its audit row have been written.
    sql.batch_execute("ALTER TABLE enrollment ADD CONSTRAINT refuse_loan CHECK (kind <> 'personal_loan') NOT VALID")
        .await.unwrap();

    let result = r.confirm(&review).await;

    assert_eq!(result, 503);
    assert!(
        r.owner
            .page(&r.f, CATALOG)
            .await
            .contains("1 pending request")
    );
    assert!(
        !r.f.audit_lines()
            .await
            .iter()
            .any(|l| l["operation"] == "request_approved")
    );
}

#[tokio::test]
async fn workspace_first_time_borrower_can_request_and_connect_without_migrating_anything() {
    let (f, _, member, _) = setup(true).await;

    let page = member.page(&f, CATALOG).await;

    assert!(page.contains("Borrow an account") && page.contains(r##"href="#offers""##));
    assert!(page.contains(&format!(
        "claudectl server connect {} --name laptop",
        f.origin
    )));
    assert!(!page.contains("migrate --all"));
}

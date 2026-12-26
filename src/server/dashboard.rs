//! Browser view for the signed-in company user: owned and borrowed accounts, loans, cached usage, and own
//! machines, plus the account actions (SAW-12695): Add and Renew (a new Claude sign-in with
//! its code pasted here), Remove (type the exact name), and Revoke a machine. Every action is
//! a same-origin POST with this session's form token; Remove, Revoke and loan changes need a sign-in
//! of the last 10 minutes. Credentials never enter a page, and the pasted code is never
//! logged or shown again.
use super::{
    app::{HttpError, Server},
    enrollment,
};
use crate::accounts::Window;
use axum::{
    Form, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::sync::Arc;

mod loans;
mod offers;
mod render;
use render::{Account, Machine, Snapshot};

type Shared = State<Arc<Server>>;

async fn landing(State(server): Shared, headers: HeaderMap) -> Response {
    // Only a live, allowed session skips the public page.
    if matches!(
        enrollment::browser_user(&server, &headers).await,
        Ok(Some(_))
    ) {
        return ([("cache-control", "no-store")], Redirect::to("/accounts")).into_response();
    }
    let ready = server.ready().await;
    // Operator configuration validated at startup, never a request header. Quote for the
    // shell, then escape for the HTML text node.
    let public_url = server.public_url().unwrap_or_default();
    let quoted = format!("'{}'", public_url.replace('\'', "'\\''"));
    let content = include_str!("dashboard/landing.html")
        .replace("<!-- SERVER -->", &enrollment::escape(&quoted))
        .replace("<!-- READY_STATE -->", if ready { "ok" } else { "bad" })
        .replace(
            "<!-- READY_LABEL -->",
            if ready {
                "Account server ready"
            } else {
                "Account server not ready"
            },
        );
    document(&content, false)
}

/// What a finished action says on the next page (`/accounts?done=...`).
fn done_text(done: Option<&str>) -> Option<&'static str> {
    Some(match done? {
        "lent" => "Approved. The borrower can link their own Claude login in Your loans.",
        "loan_linked" => "Login linked. Run the alias with your own credentials and usage limits.",
        "loan_ended" => "Loan ended. Previously issued tokens work until they expire.",
        "offer_opened" => "Open for requests. Workspace members can now see this offer.",
        "offer_closed" => "Offer closed. Requests have been cleared.",
        "access_requested" => "Request sent to the owner. Check Open for requests for updates.",
        "request_removed" => "Request removed.",
        "request_declined" => "Request declined.",
        "saved" => "Account saved.",
        "removed" => "Account removed.",
        "revoked" => "Machine revoked. Its access tokens stay valid until they expire.",
        "reset" => "Limit reset applied.",
        "reset_already_used" => "The limit reset was already used; no reset was spent.",
        "reset_not_limited" => "The limit was no longer exhausted; no reset was used.",
        "reset_pending" => "Reset accepted; refresh the dashboard to confirm settlement.",
        _ => return None,
    })
}

async fn accounts(
    State(server): Shared,
    headers: HeaderMap,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let done = done_text(query.get("done").map(String::as_str));
    match snapshot(&server, &headers, done).await {
        Ok(Some(snapshot)) => document(&render::overview(&snapshot), true),
        Ok(None) => (
            [("cache-control", "no-store")],
            Redirect::to("/accounts/sign-in"),
        )
            .into_response(),
        Err(error) if error.status == StatusCode::UNAUTHORIZED => {
            // A dead session cookie: expire it and offer sign-in.
            let mut response = enrollment::dashboard_error(error);
            if let Some(cookie) = enrollment::expired_session(&server) {
                response
                    .headers_mut()
                    .append("set-cookie", cookie.parse().expect("generated cookie"));
            }
            response
        }
        Err(error) if error.status == StatusCode::FORBIDDEN => enrollment::dashboard_error(error),
        Err(error) => {
            let mut response = document(include_str!("dashboard/error.html"), true);
            *response.status_mut() = error.status;
            response
        }
    }
}

async fn snapshot(
    server: &Server,
    headers: &HeaderMap,
    done: Option<&'static str>,
) -> Result<Option<Snapshot>, HttpError> {
    let Some(browser) = enrollment::browser_session(server, headers).await? else {
        return Ok(None);
    };
    let workspace_loans = server
        .workspace_loans(&browser)
        .await
        .map(|r| r.map_err(|_| ()));
    let offers = offers::cards(server, &browser).await.map_err(|_| ());
    let (user, email, csrf) = (browser.user, browser.email, browser.csrf);
    let unavailable = |_| server.error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable");
    let engine = server.engine();
    // The stored observations of this user's accounts, in one owner-scoped read with no
    // poll lock. A failed read, or one account that does not unseal, shows as no data and
    // is counted; it never fails the page.
    let mut usages = engine.cached_usages(&user).await.unwrap_or_else(|_| {
        server.error(StatusCode::SERVICE_UNAVAILABLE, "usage_unavailable");
        Default::default()
    });
    let mut accounts = Vec::new();
    for account in engine.accounts(&user).await.map_err(unavailable)? {
        let usage = match usages.remove(&account.account_id) {
            Some(Ok(usage)) => usage,
            Some(Err(_)) => {
                server.error(StatusCode::SERVICE_UNAVAILABLE, "usage_unavailable");
                Default::default()
            }
            None => Default::default(),
        };
        accounts.push(dashboard_account(
            account,
            usage,
            server.browser_resets_enabled(),
        ));
    }
    // An approved alias projects only the recipient’s own linked login and cached usage.
    let loans = match server.loan_listing(&user, false).await {
        Ok(mut listing) => {
            for borrowed in listing.borrowed {
                let id = borrowed.id().to_owned();
                match borrowed.dashboard(server, &user).await {
                    Ok(Some((account, usage))) => {
                        accounts.push(dashboard_account(account, usage, false))
                    }
                    // Returned, revoked or replaced while we read usage.
                    Ok(None) => listing.summaries.retain(|loan| loan.id != id),
                    // The cached account failed to load. Keep the metadata so
                    // the user can still return the loan.
                    Err(_) => {}
                }
            }
            Some(listing.summaries)
        }
        Err(_) => None,
    };
    let machines = server
        .store()
        .machines(&user)
        .await
        .map_err(unavailable)?
        .into_iter()
        .map(|m| Machine {
            id: m.id,
            revoked: m.revoked,
            last_seen_at: m.last_seen_at,
        })
        .collect();
    // Revalidate after the awaited reads: a sign-out or a disable meanwhile wins.
    if enrollment::browser_user(server, headers).await?.is_none() {
        return Ok(None);
    }
    Ok(Some(Snapshot {
        public_url: server.public_url().unwrap_or_default().into(),
        show_login_loans: server.show_login_loans(&email),
        email,
        server_time: chrono::Utc::now().timestamp(),
        accounts,
        loans,
        workspace_loans,
        offers,
        machines,
        csrf,
        done,
        browser_resets: server.browser_resets_enabled(),
    }))
}

fn dashboard_account(
    account: super::engine::Account,
    usage: super::engine::Usage,
    browser_resets: bool,
) -> Account {
    let borrowed = crate::central::loans::borrowed_id(&account.account_id).is_some();
    let observed = windows(&usage);
    let now_secs = chrono::Utc::now().timestamp();
    let reset_grant = if !borrowed && browser_resets {
        reset_grant(&usage, observed.limit_reset_offers.as_ref())
    } else {
        None
    };
    let reset_offer_summary = reset_grant.as_ref().and_then(|_| {
        usage
            .reset_offers
            .first()
            .map(crate::limit_resets::OfferSummary::summary)
    });
    let usable_resets = if borrowed {
        0
    } else {
        usable_reset_count(&usage, now_secs)
    };
    Account {
        id: account.account_id,
        alias: account.alias,
        available: account.available,
        migration: account.migration.into(),
        windows: observed.windows,
        limit_reset_offers: if borrowed {
            None
        } else {
            observed.limit_reset_offers
        },
        usable_resets,
        reset_grant,
        reset_offer_summary,
        observed_at: usage.observed_at.map(|ms| ms / 1000),
        usage_stale: observed.stale,
        billed: observed.billed,
    }
}

/// The signed-in browser for an action, or the response to send instead: sign-in without
/// a session, the error page for a dead or refused one.
async fn signed_in(
    server: &Server,
    headers: &HeaderMap,
) -> Result<enrollment::Browser, Box<Response>> {
    match enrollment::browser_session(server, headers).await {
        Ok(Some(browser)) => Ok(browser),
        Ok(None) => Err(Box::new(sign_in_again())),
        Err(error) => Err(Box::new(enrollment::dashboard_error(error))),
    }
}
/// A page or a redirect after an action; never cached.
fn page(content: String) -> Response {
    document(&content, false)
}
fn after(done: &str) -> Response {
    (
        [("cache-control", "no-store")],
        Redirect::to(&format!("/accounts?done={done}")),
    )
        .into_response()
}
fn refuse(server: &Server, status: StatusCode, reason: &'static str) -> Response {
    enrollment::dashboard_error(server.error(status, reason))
}
/// This user's account with this ID.
async fn own_account(
    server: &Server,
    user: &str,
    id: &str,
) -> Result<super::engine::Account, Box<Response>> {
    let accounts = server.engine().accounts(user).await.map_err(|_| {
        refuse(
            server,
            StatusCode::SERVICE_UNAVAILABLE,
            "registry_unavailable",
        )
    })?;
    accounts
        .into_iter()
        .find(|a| a.account_id == id)
        .ok_or_else(|| Box::new(refuse(server, StatusCode::NOT_FOUND, "account_not_found")))
}
/// Remove, Revoke and loan changes: a sign-in of the last 10 minutes, else a new sign-in first.
fn fresh_sign_in(browser: &enrollment::Browser) -> Result<(), Box<Response>> {
    if enrollment::recent_sign_in(browser.signed_in_at, chrono::Utc::now().timestamp_millis()) {
        Ok(())
    } else {
        Err(Box::new(sign_in_again()))
    }
}
/// To the Google sign-in, which returns to the dashboard.
fn sign_in_again() -> Response {
    (
        [("cache-control", "no-store")],
        Redirect::to("/accounts/sign-in"),
    )
        .into_response()
}

async fn add_form(State(server): Shared, headers: HeaderMap) -> Response {
    match signed_in(&server, &headers).await {
        Ok(browser) => page(render::add_page(&browser.email, &browser.csrf)),
        Err(response) => *response,
    }
}
#[derive(serde::Deserialize)]
struct ManageQuery {
    account: String,
}
async fn manage(
    State(server): Shared,
    headers: HeaderMap,
    Query(query): Query<ManageQuery>,
) -> Response {
    let browser = match signed_in(&server, &headers).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    let account = match own_account(&server, &browser.user, &query.account).await {
        Ok(account) => account,
        Err(response) => return *response,
    };
    let machines = match server.store().machines(&browser.user).await {
        Ok(machines) => machines.iter().filter(|m| !m.revoked).count(),
        Err(_) => {
            return refuse(
                &server,
                StatusCode::SERVICE_UNAVAILABLE,
                "registry_unavailable",
            );
        }
    };
    page(render::manage_page(
        &browser.email,
        &account.alias,
        &account.account_id,
        &browser.csrf,
        machines,
        offers::control(&server, &browser, &account.account_id).await,
        server.show_login_loans(&browser.email),
    ))
}
/// Start a Claude sign-in owned by the dashboard and show its page.
async fn start_login(
    server: &Server,
    browser: &enrollment::Browser,
    alias: &str,
    renew: bool,
) -> Response {
    match server
        .engine()
        .start_login(
            &browser.user,
            super::engine::DASHBOARD_MACHINE,
            alias,
            renew,
        )
        .await
    {
        Ok(login) => page(render::login_page(
            &browser.email,
            alias,
            renew,
            &login.authorize_url,
            &login.id,
            &browser.csrf,
        )),
        Err(error) => {
            let reason = super::engine::login_reason_or(&error, "login_not_started");
            enrollment::dashboard_error(server.login_error(
                StatusCode::BAD_REQUEST,
                "dashboard_login_start",
                reason,
                &error,
            ))
        }
    }
}
#[derive(serde::Deserialize)]
struct AddForm {
    csrf: String,
    alias: String,
}
async fn add(State(server): Shared, headers: HeaderMap, Form(form): Form<AddForm>) -> Response {
    let browser = match signed_in(&server, &headers).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    if let Err(error) = enrollment::check_form(&server, &headers, &browser, &form.csrf) {
        return enrollment::dashboard_error(error);
    }
    start_login(&server, &browser, form.alias.trim(), false).await
}
#[derive(serde::Deserialize)]
struct AccountForm {
    csrf: String,
    account: String,
}

#[derive(serde::Deserialize)]
struct ResetForm {
    csrf: String,
    account: String,
}

async fn reset(State(server): Shared, headers: HeaderMap, Form(form): Form<ResetForm>) -> Response {
    if !server.browser_resets_enabled() {
        return refuse(&server, StatusCode::NOT_FOUND, "not_found");
    }
    let browser = match signed_in(&server, &headers).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    if let Err(error) = enrollment::check_form(&server, &headers, &browser, &form.csrf) {
        return enrollment::dashboard_error(error);
    }
    if let Err(response) = fresh_sign_in(&browser) {
        return *response;
    }
    if let Err(response) = own_account(&server, &browser.user, &form.account).await {
        return *response;
    }
    let actor = format!("dashboard:{}", browser.email);
    match server
        .engine()
        .apply_reset(&browser.user, &actor, &form.account)
        .await
    {
        Ok(result) if result == "not_limited" => after("reset_not_limited"),
        Ok(result) if result == "already_used" => after("reset_already_used"),
        Ok(result) if result == "pending" => after("reset_pending"),
        Ok(_) => after("reset"),
        Err(error) => {
            eprintln!(
                "{}",
                serde_json::json!({"operation":"account_reset","stage":"dashboard","reason":"reset_unavailable","error":error.to_string()})
            );
            refuse(
                &server,
                StatusCode::SERVICE_UNAVAILABLE,
                "reset_unavailable",
            )
        }
    }
}
async fn renew(
    State(server): Shared,
    headers: HeaderMap,
    Form(form): Form<AccountForm>,
) -> Response {
    let browser = match signed_in(&server, &headers).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    if let Err(error) = enrollment::check_form(&server, &headers, &browser, &form.csrf) {
        return enrollment::dashboard_error(error);
    }
    let account = match own_account(&server, &browser.user, &form.account).await {
        Ok(account) => account,
        Err(response) => return *response,
    };
    // A new Claude sign-in for the same account; never a forced token refresh.
    start_login(&server, &browser, &account.alias, true).await
}
#[derive(serde::Deserialize)]
struct LoginForm {
    csrf: String,
    login: String,
    code: String,
}
async fn finish_login(
    State(server): Shared,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let browser = match signed_in(&server, &headers).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    if let Err(error) = enrollment::check_form(&server, &headers, &browser, &form.csrf) {
        return enrollment::dashboard_error(error);
    }
    match server
        .engine()
        .finish_login(
            &browser.user,
            super::engine::DASHBOARD_MACHINE,
            &form.login,
            &form.code,
        )
        .await
    {
        Ok(_) => after("saved"),
        Err(error) => {
            let reason = super::engine::login_reason(&error);
            enrollment::dashboard_error(server.login_error(
                StatusCode::BAD_REQUEST,
                "dashboard_login_complete",
                reason,
                &error,
            ))
        }
    }
}
#[derive(serde::Deserialize)]
struct RemoveForm {
    csrf: String,
    account: String,
    confirm: String,
}
async fn remove(
    State(server): Shared,
    headers: HeaderMap,
    Form(form): Form<RemoveForm>,
) -> Response {
    let browser = match signed_in(&server, &headers).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    if let Err(error) = enrollment::check_form(&server, &headers, &browser, &form.csrf) {
        return enrollment::dashboard_error(error);
    }
    if let Err(response) = fresh_sign_in(&browser) {
        return *response;
    }
    let account = match own_account(&server, &browser.user, &form.account).await {
        Ok(account) => account,
        Err(response) => return *response,
    };
    // The exact name, case included: no prefix, no short name.
    if form.confirm != account.alias {
        return refuse(&server, StatusCode::BAD_REQUEST, "confirmation_mismatch");
    }
    let actor = format!("dashboard:{}", browser.email);
    match server
        .engine()
        .remove_from_dashboard(&browser.user, &actor, &account.account_id)
        .await
    {
        Ok(()) => after("removed"),
        Err(_) => refuse(
            &server,
            StatusCode::SERVICE_UNAVAILABLE,
            "persistence_failed",
        ),
    }
}
#[derive(serde::Deserialize)]
struct RevokeForm {
    csrf: String,
    machine: String,
}
async fn revoke(
    State(server): Shared,
    headers: HeaderMap,
    Form(form): Form<RevokeForm>,
) -> Response {
    let browser = match signed_in(&server, &headers).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    if let Err(error) = enrollment::check_form(&server, &headers, &browser, &form.csrf) {
        return enrollment::dashboard_error(error);
    }
    if let Err(response) = fresh_sign_in(&browser) {
        return *response;
    }
    // One atomic active-to-revoked change: only the request that made it audits, so a
    // repeated or overlapping submit writes no second audit line.
    match server
        .store()
        .revoke_active_machine(&form.machine, &browser.user)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            let known = server
                .store()
                .machines(&browser.user)
                .await
                .map(|machines| machines.iter().any(|m| m.id == form.machine));
            return match known {
                Ok(true) => refuse(&server, StatusCode::CONFLICT, "machine_already_revoked"),
                Ok(false) => refuse(&server, StatusCode::NOT_FOUND, "machine_not_found"),
                Err(_) => refuse(
                    &server,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "registry_unavailable",
                ),
            };
        }
        Err(_) => {
            return refuse(
                &server,
                StatusCode::SERVICE_UNAVAILABLE,
                "persistence_failed",
            );
        }
    }
    let actor = format!("dashboard:{}", browser.email);
    let audited = server
        .engine()
        .audit(&super::audit::Event {
            operation: "machine_revoke",
            machine: super::engine::DASHBOARD_MACHINE,
            account: "",
            result: "ok",
            rotated: None,
            target: Some(&form.machine),
            reason: None,
            actor: Some(&actor),
        })
        .await;
    match audited {
        Ok(()) => after("revoked"),
        Err(_) => refuse(
            &server,
            StatusCode::SERVICE_UNAVAILABLE,
            "audit_unavailable",
        ),
    }
}

/// What the dashboard shows of a stored observation.
struct Observed {
    limit_reset_offers: Option<crate::limit_resets::Offers>,
    windows: Vec<Window>,
    /// No usage figure at all, or the server marked it stale.
    stale: bool,
    /// Extra usage is not known to be off (the CLI's rule for server accounts).
    billed: bool,
}

/// Count usable resets from the server-sealed `reset_offers` list (already filtered by
/// canonical window exhaustion, provider grant ID presence, pause/blocking flags, and start time).
fn usable_reset_count(usage: &crate::server::engine::Usage, now_secs: i64) -> u64 {
    if usage.stale || usage.selected_offer_expired_at(now_secs) {
        return 0;
    }
    usage
        .reset_offers
        .iter()
        .filter(|o| o.expiry().is_none_or(|at| at > now_secs))
        .fold(0_u64, |sum, o| sum.saturating_add(o.resets_left))
}

fn reset_grant(
    usage: &crate::server::engine::Usage,
    offers: Option<&crate::limit_resets::Offers>,
) -> Option<String> {
    let now = chrono::Utc::now().timestamp();
    if usage.stale || usage.selected_offer_expired_at(now) {
        return None;
    }
    let parsed = usage
        .data
        .as_ref()
        .and_then(|data| serde_json::from_value::<crate::api::UsageResponse>(data.clone()).ok())?;
    let mut exhausted = crate::limit_resets::exhausted_windows(&parsed);
    for window in &usage.reset_windows {
        if !exhausted.contains(&window.as_str()) {
            exhausted.push(window.as_str());
        }
    }
    let offers = offers?;
    (usage.reset_grant_id.is_some()
        && offers.has_usable_offer_at(&exhausted, usage.reset_at_limit, now))
    .then(|| "available".into())
}

/// The windows of a stored observation. An observation without any usage figure is
/// stale, never fresh.
fn windows(usage: &crate::server::engine::Usage) -> Observed {
    let parsed = usage
        .data
        .as_ref()
        .and_then(|d| serde_json::from_value::<crate::api::UsageResponse>(d.clone()).ok());
    let shared = parsed
        .as_ref()
        .map(crate::accounts::windows)
        .unwrap_or_default();
    // Partial usage is not stale: `accounts::state` reads it (a known full window stays a
    // limit; otherwise it is unknown and never picked), as in the CLI.
    let empty = !shared
        .iter()
        .any(|w| matches!(w.name, "5h" | "week") && w.used.is_some());
    let billed = parsed
        .as_ref()
        .and_then(|u| u.extra_usage.as_ref())
        .and_then(|e| e.is_enabled)
        != Some(false);
    Observed {
        limit_reset_offers: parsed.and_then(|usage| usage.cedar_ember),
        windows: shared,
        stale: usage.stale || empty,
        billed,
    }
}

fn document(content: &str, refresh: bool) -> Response {
    let styles = include_str!("dashboard/style.css");
    let script = include_str!("dashboard/copy.js");
    let style_hash = STANDARD.encode(Sha256::digest(styles.as_bytes()));
    let script_hash = STANDARD.encode(Sha256::digest(script.as_bytes()));
    let policy = format!(
        "default-src 'none'; style-src 'sha256-{style_hash}'; script-src 'sha256-{script_hash}'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"
    );
    let refresh = if refresh {
        // To `/accounts` itself: a finished action's note (`?done=`) shows once.
        r#"<meta http-equiv="refresh" content="60; url=/accounts">"#
    } else {
        ""
    };
    let html = include_str!("dashboard/page.html")
        .replace("<!-- ACCOUNT_REFRESH -->", refresh)
        .replace("<!-- STYLES -->", &format!("<style>{styles}</style>"))
        .replace("<!-- CONTENT -->", content)
        .replace("<!-- SCRIPT -->", &format!("<script>{script}</script>"))
        .replace("<!-- VERSION -->", env!("CARGO_PKG_VERSION"));
    (
        [
            ("cache-control", "no-store"),
            ("referrer-policy", "same-origin"),
            ("x-content-type-options", "nosniff"),
            ("content-security-policy", policy.as_str()),
        ],
        Html(html),
    )
        .into_response()
}

pub(super) fn routes(router: Router<Arc<Server>>) -> Router<Arc<Server>> {
    router
        .route("/", get(landing))
        .route("/accounts", get(accounts))
        .route(
            "/accounts/sign-in",
            get(|state| async move {
                enrollment::sign_in(state)
                    .await
                    .unwrap_or_else(enrollment::dashboard_sign_in_error)
            }),
        )
        .route("/accounts/add", get(add_form).post(add))
        .route("/accounts/manage", get(manage))
        .route("/accounts/loans/new", get(loans::new))
        .route("/accounts/loans/review", post(loans::review))
        .route("/accounts/loans/create", post(loans::create))
        .route("/accounts/loans/link", post(loans::link))
        .route("/accounts/loans/end", post(loans::end))
        .route("/accounts/offers", post(offers::change))
        .route("/accounts/renew", post(renew))
        .route("/accounts/reset", post(reset))
        .route("/accounts/login", post(finish_login))
        .route("/accounts/remove", post(remove))
        .route("/machines/revoke", post(revoke))
        .route(
            "/accounts/sign-out",
            post(|state, headers| async move {
                enrollment::sign_out(state, headers)
                    .await
                    .unwrap_or_else(enrollment::dashboard_error)
            }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_and_revoke_send_an_old_sign_in_to_google_first() {
        let browser = |signed_in_at| enrollment::Browser {
            user: "u".into(),
            email: "a@sawmills.ai".into(),
            workspace: None,
            csrf: "t".into(),
            signed_in_at,
        };
        let now = chrono::Utc::now().timestamp_millis();
        for old in [None, Some(now - enrollment::REAUTH_MS - 1_000)] {
            let response = *fresh_sign_in(&browser(old)).unwrap_err();
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(response.headers()["location"], "/accounts/sign-in");
        }
        assert!(fresh_sign_in(&browser(Some(now))).is_ok());
    }

    #[test]
    fn the_accounts_page_refreshes_to_itself_without_the_finished_action() {
        let page = document("x", true);
        let body = futures_body(page);
        assert!(body.contains(r#"content="60; url=/accounts""#), "{body}");
    }
    #[test]
    fn finished_reset_messages_distinguish_an_already_used_reset() {
        assert_eq!(
            done_text(Some("reset_already_used")),
            Some("The limit reset was already used; no reset was spent.")
        );
    }

    #[tokio::test]
    async fn browser_reset_is_not_found_when_the_flag_is_off() {
        const GATE: &str = "CLAUDECTL_CENTRAL_BROWSER_RESETS";
        if std::env::var(GATE).as_deref() != Ok("0") {
            // Own process: the gate is read from the environment that all tests share.
            let name = "server::dashboard::tests::browser_reset_is_not_found_when_the_flag_is_off";
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env(GATE, "0")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{stdout}");
            assert!(stdout.contains("1 passed"), "{stdout}");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let (state, key) = (root.path().join("state"), root.path().join("key"));
        crate::server::app::setup(&state, &key).unwrap();
        let server = Server::open(crate::server::app::Config {
            store: crate::server::app::StoreConfig::File(state),
            key,
            allowed_users: vec!["amir@sawmills.ai".into()],
            sso: None,
            metrics_token_hash: None,
            endpoints: crate::server::engine::Endpoints {
                api: "http://127.0.0.1:9".into(),
                token: "http://127.0.0.1:9/token".into(),
            },
        })
        .await
        .unwrap();
        let response = reset(
            State(server),
            HeaderMap::new(),
            Form(ResetForm {
                csrf: "unused".into(),
                account: "foreign".into(),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn reset_owner_check_rejects_another_users_account() {
        let root = tempfile::tempdir().unwrap();
        let (state, key) = (root.path().join("state"), root.path().join("key"));
        crate::server::app::setup(&state, &key).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let provider = axum::Router::new().route(
            "/api/oauth/profile",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "account": {"uuid": "a"},
                    "organization": {"uuid": "o"}
                }))
            }),
        );
        let provider_task = tokio::spawn(async move {
            axum::serve(listener, provider).await.unwrap();
        });
        let server = Server::open(crate::server::app::Config {
            store: crate::server::app::StoreConfig::File(state),
            key,
            allowed_users: vec!["amir@sawmills.ai".into()],
            sso: None,
            metrics_token_hash: None,
            endpoints: crate::server::engine::Endpoints {
                api: endpoint,
                token: "http://127.0.0.1:9/token".into(),
            },
        })
        .await
        .unwrap();
        let account = server
            .engine()
            .admit(
                "other-user",
                "foreign",
                "seed-foreign",
                crate::server::engine::Grant {
                    access_token: "access".into(),
                    refresh_token: "refresh".into(),
                    expires_at: chrono::Utc::now().timestamp_millis() + 3_600_000,
                    scopes: vec!["user:inference".into(), "user:profile".into()],
                },
                None,
            )
            .await
            .unwrap();
        let response = match own_account(server.as_ref(), "amir", &account.account_id).await {
            Ok(_) => panic!("foreign account was accepted"),
            Err(response) => *response,
        };
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        provider_task.abort();
    }

    fn futures_body(response: Response) -> String {
        let bytes = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(axum::body::to_bytes(response.into_body(), usize::MAX))
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn partial_usage_is_unknown_but_a_known_full_window_stays_a_limit() {
        let usage = |data| crate::server::engine::Usage {
            data: Some(data),
            ..Default::default()
        };
        let state = |data| {
            let o = windows(&usage(data));
            (o.stale, crate::accounts::state(&o.windows))
        };
        // The shared rule decides, not a stale flag: a partial response is unknown
        // (never picked), and a confirmed full 5h window stays a visible limit.
        let (stale, partial) = state(serde_json::json!({
            "five_hour": {"utilization": null},
            "seven_day": {"utilization": 1.0}
        }));
        assert!(!stale);
        assert_eq!(partial, crate::accounts::State::Unknown);
        let (stale, full) = state(serde_json::json!({"five_hour": {"utilization": 100.0}}));
        assert!(!stale);
        assert!(
            matches!(full, crate::accounts::State::Limit { window: "5h", .. }),
            "{full:?}"
        );
    }

    #[tokio::test]
    async fn the_landing_badge_follows_readiness_and_goes_down_during_drain() {
        let root = tempfile::tempdir().unwrap();
        let (state, key) = (root.path().join("state"), root.path().join("key"));
        crate::server::app::setup(&state, &key).unwrap();
        let server = Server::open(crate::server::app::Config {
            store: crate::server::app::StoreConfig::File(state),
            key,
            allowed_users: vec!["amir@sawmills.ai".into()],
            sso: None,
            metrics_token_hash: None,
            endpoints: crate::server::engine::Endpoints {
                api: "http://127.0.0.1:9".into(),
                token: "http://127.0.0.1:9/token".into(),
            },
        })
        .await
        .unwrap();
        let badge = |server: Arc<Server>| async move {
            let response = landing(State(server), HeaderMap::new()).await;
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            String::from_utf8(body.to_vec()).unwrap()
        };
        let ready_body = badge(server.clone()).await;
        assert!(ready_body.contains("Account server ready"), "{ready_body}");
        assert!(ready_body.contains(r#"class="state ok""#), "{ready_body}");
        // The same signal as /ready: a draining replica is not ready, even with a live store.
        server.begin_drain();
        assert!(!server.ready().await);
        let body = badge(server.clone()).await;
        assert!(body.contains("Account server not ready"), "{body}");
        assert!(body.contains(r#"class="state bad""#), "{body}");
        assert!(!body.contains(r#"class="state ok""#), "{body}");
    }

    #[test]
    fn a_cache_object_without_usage_figures_is_stale() {
        let usage = |data| crate::server::engine::Usage {
            data: Some(data),
            observed_at: Some(1),
            next_retry_at: i64::MAX,
            stale: false,
            ..Default::default()
        };
        for data in [
            serde_json::json!({}),
            serde_json::json!({"five_hour": null, "seven_day": {"utilization": null}}),
        ] {
            let o = windows(&usage(data));
            assert!(o.stale, "no usage figure must not read as fresh");
        }
        let o = windows(&usage(serde_json::json!({
            "five_hour": {"utilization": 12.0, "resets_at": "2099-01-01T00:00:00Z"},
            "extra_usage": {"is_enabled": false},
            "limits": [{"kind": "weekly_scoped", "percent": 100.0,
                "scope": {"model": {"id": null, "display_name": "Fable"}, "surface": null}}]
        })));
        assert_eq!(o.windows[0].used, Some(12.0));
        // No week figure: not stale; `accounts::state` reads the partial usage.
        assert!(!o.stale);
        assert_eq!(
            o.windows
                .iter()
                .find(|w| w.name == "Fable")
                .and_then(|w| w.used),
            Some(100.0)
        );
        assert!(!o.billed, "extra usage known off");
        // Missing extra-usage data is not proof: billed.
        let missing = windows(&usage(
            serde_json::json!({"five_hour": {"utilization": 1.0}}),
        ));
        assert!(missing.billed);
    }

    #[test]
    fn reset_grant_handles_fable_anytime_and_surface_ineligible_offers() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let make = |raw: serde_json::Value, at_limit: Option<bool>, grant_id: Option<&str>| {
            let offers: Option<crate::limit_resets::Offers> = raw
                .get("cedar_ember")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok());
            let mut data = raw;
            if let Some(ref o) = offers {
                data["cedar_ember"] = serde_json::to_value(o).unwrap();
            }
            let usage = crate::server::engine::Usage {
                data: Some(data),
                observed_at: Some(now_ms),
                next_retry_at: now_ms + 300_000,
                stale: false,
                reset_grant_id: grant_id.map(str::to_owned),
                reset_windows: offers
                    .as_ref()
                    .map(|o| {
                        o.provider_exhausted()
                            .into_iter()
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
                reset_at_limit: at_limit,
                ..Default::default()
            };
            let observed = windows(&usage);
            reset_grant(&usage, observed.limit_reset_offers.as_ref())
        };

        // 1. Live v2 fixture (weekly exhausted + weekly/Fable grants) -> available.
        let v2: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/limit-reset-offers-v2.json"
        ))
        .unwrap();
        assert_eq!(
            make(v2.clone(), Some(true), Some("g1")).as_deref(),
            Some("available")
        );

        // 2. Anytime grants (use_requires_limit=false, usable_now=true) when at_limit=false -> available.
        let mut anytime = v2.clone();
        anytime["seven_day"]["utilization"] = serde_json::json!(46.0);
        anytime["cedar_ember"]["at_limit"] = serde_json::json!(false);
        anytime["cedar_ember"]["exhausted"] = serde_json::json!([]);
        assert_eq!(
            make(anytime, Some(false), Some("g1")).as_deref(),
            Some("available")
        );

        // 3. Fable-only exhausted (seven_day=80%, fable_weekly=100%) -> available.
        let fable_only = serde_json::json!({
            "five_hour": {"utilization": 5.0},
            "seven_day": {"utilization": 80.0},
            "limits": [{"kind": "weekly_scoped", "percent": 100.0,
                "scope": {"model": {"id": null, "display_name": "Fable"}, "surface": null}}],
            "cedar_ember": {
                "eligible": true,
                "at_limit": true,
                "exhausted": ["seven_day_overage_included"],
                "grants": [{
                    "id": "g-fable",
                    "resets_left": 1,
                    "clears": ["seven_day_overage_included"],
                    "gives_back_weekly": true,
                    "use_requires_limit": true,
                    "usable_now": true,
                    "ends_at": "2100-03-09T07:59:00Z"
                }]
            }
        });
        assert_eq!(
            make(fable_only, Some(true), Some("g-fable")).as_deref(),
            Some("available")
        );

        // 4. Limit-gated Fable gives_back_weekly on seven_day exhaustion -> available.
        let gated_fable = serde_json::json!({
            "seven_day": {"utilization": 100.0},
            "cedar_ember": {
                "eligible": true,
                "at_limit": true,
                "exhausted": ["seven_day"],
                "grants": [{
                    "id": "g-fable",
                    "resets_left": 1,
                    "clears": ["seven_day_overage_included"],
                    "gives_back_weekly": true,
                    "use_requires_limit": true,
                    "usable_now": true,
                    "ends_at": "2100-03-09T07:59:00Z"
                }]
            }
        });
        assert_eq!(
            make(gated_fable, Some(true), Some("g-fable")).as_deref(),
            Some("available")
        );

        // 5. Limit-gated grant (default use_requires_limit=true) with at_limit=false -> disabled.
        let gated_not_limited = serde_json::json!({
            "seven_day": {"utilization": 50.0},
            "cedar_ember": {
                "eligible": true,
                "at_limit": false,
                "grants": [{
                    "id": "g-gated",
                    "resets_left": 1,
                    "clears": ["seven_day"],
                    "usable_now": true,
                    "ends_at": "2100-03-09T07:59:00Z"
                }]
            }
        });
        assert_eq!(make(gated_not_limited, Some(false), Some("g-gated")), None);

        // 6. Surface-ineligible (eligible=false) -> disabled.
        let ineligible = serde_json::json!({
            "seven_day": {"utilization": 100.0},
            "cedar_ember": {
                "eligible": false,
                "ineligible_reason": "surface",
                "at_limit": false,
                "grants": []
            }
        });
        assert_eq!(make(ineligible, Some(false), None), None);
    }
}

#[cfg(test)]
mod preview {
    use super::*;

    /// Writes synthetic pages for screenshots: `DASHBOARD_PREVIEW_DIR=<dir> cargo test
    /// --features server --lib dashboard::preview -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn write_preview_pages() {
        let dir = std::path::PathBuf::from(std::env::var("DASHBOARD_PREVIEW_DIR").unwrap());
        let body = |r: Response| async move {
            String::from_utf8(
                axum::body::to_bytes(r.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap()
        };
        let now = chrono::Utc::now().timestamp();
        let window = |name, used: f64, hours: i64| Window {
            name,
            used: Some(used),
            resets_at: Some(now + hours * 3600 + 300),
        };
        let account =
            |alias: &str, five, week, week_hours, migration: &str, age_secs: i64| Account {
                id: alias.replace('@', "-at-"),
                alias: alias.into(),
                available: true,
                migration: migration.into(),
                windows: vec![
                    Window {
                        name: "5h",
                        used: Some(five),
                        resets_at: if five > 0.0 {
                            Some(now + 58 * 60)
                        } else {
                            None
                        },
                    },
                    window("week", week, week_hours),
                ],
                limit_reset_offers: None,
                usable_resets: 0,
                reset_grant: None,
                reset_offer_summary: None,
                observed_at: Some(now - age_secs),
                usage_stale: false,
                billed: false,
            };
        let two_offers: crate::limit_resets::Offers = serde_json::from_value(serde_json::json!({
            "eligible": true,
            "at_limit": false,
            "grants": [
                {
                    "id": "preview-1",
                    "resets_left": 1,
                    "clears": ["seven_day", "seven_day_overage_included"],
                    "use_requires_limit": false,
                    "usable_now": true,
                    "ends_at": "2026-12-10T22:00:00Z"
                },
                {
                    "id": "preview-2",
                    "resets_left": 1,
                    "clears": ["seven_day_overage_included"],
                    "gives_back_weekly": true,
                    "use_requires_limit": false,
                    "usable_now": true,
                    "ends_at": "2027-03-09T07:59:00Z"
                }
            ]
        }))
        .unwrap();
        let three_offers: crate::limit_resets::Offers = serde_json::from_value(serde_json::json!({
            "eligible": true,
            "at_limit": true,
            "exhausted": ["seven_day_overage_included"],
            "grants": [
                {
                    "id": "preview-a",
                    "resets_left": 1,
                    "clears": ["five_hour", "seven_day", "seven_day_overage_included"],
                    "use_requires_limit": false,
                    "usable_now": true,
                    "ends_at": "2026-12-10T22:00:00Z"
                },
                {
                    "id": "preview-b",
                    "resets_left": 1,
                    "clears": ["five_hour", "seven_day_overage_included"],
                    "gives_back_weekly": true,
                    "use_requires_limit": false,
                    "usable_now": true,
                    "ends_at": "2027-03-09T07:59:00Z"
                },
                {
                    "id": "preview-c",
                    "resets_left": 1,
                    "clears": ["five_hour", "seven_day_overage_included"],
                    "gives_back_weekly": true,
                    "use_requires_limit": false,
                    "usable_now": true,
                    "ends_at": "2027-03-09T07:59:00Z"
                }
            ]
        }))
        .unwrap();
        let with_fable_offers =
            |mut a: Account, fable_used: f64, offers: Option<crate::limit_resets::Offers>| {
                a.windows.push(Window {
                    name: "Fable",
                    used: Some(fable_used),
                    resets_at: None,
                });
                if let Some(ref o) = offers {
                    a.usable_resets = o.count(now);
                    a.reset_grant = Some("available".into());
                    a.reset_offer_summary = o.active(now).first().map(|offer| offer.summary(now));
                }
                a.limit_reset_offers = offers;
                a
            };
        let full = Snapshot {
            public_url: "https://accounts.example.com".into(),
            loans: Some(vec![]),
            show_login_loans: true,
            workspace_loans: None,
            offers: Ok(vec![]),
            email: "amir@sawmills.ai".into(),
            server_time: now,
            accounts: vec![
                with_fable_offers(
                    account("amir2@sawmills.ai", 0.0, 90.0, 131, "rotated", 240),
                    81.0,
                    Some(two_offers.clone()),
                ),
                with_fable_offers(
                    account("amir4@sawmills.ai", 0.0, 56.0, 151, "rotated", 120),
                    50.0,
                    Some(two_offers.clone()),
                ),
                with_fable_offers(
                    account("amir@sawmills.ai", 27.0, 82.0, 61, "rotated", 60),
                    100.0,
                    Some(three_offers),
                ),
                with_fable_offers(
                    account("amir3@sawmills.ai", 0.0, 100.0, 68, "rotated", 58),
                    83.0,
                    Some(two_offers.clone()),
                ),
                with_fable_offers(
                    account("amir5@sawmills.ai", 0.0, 100.0, 2, "rotated", 120),
                    59.0,
                    Some(two_offers.clone()),
                ),
                with_fable_offers(
                    account("amir6@sawmills.ai", 0.0, 100.0, 43, "rotated", 90),
                    27.0,
                    Some(two_offers.clone()),
                ),
                with_fable_offers(
                    account("amir7@sawmills.ai", 0.0, 100.0, 76, "rotated", 150),
                    80.0,
                    Some(two_offers),
                ),
            ],
            machines: vec![
                Machine {
                    id: "mac-mini-3f9a1c0e7b24".into(),
                    revoked: false,
                    last_seen_at: Some((now - 240) * 1000),
                },
                Machine {
                    id: "devbox-81d0aa5c9e13".into(),
                    revoked: false,
                    last_seen_at: Some((now - 45) * 1000),
                },
                Machine {
                    id: "old-laptop-0c4e19b2d7aa".into(),
                    revoked: true,
                    last_seen_at: None,
                },
            ],
            csrf: "preview".into(),
            done: None,
            browser_resets: true,
        };
        let empty = Snapshot {
            public_url: full.public_url.clone(),
            loans: Some(vec![]),
            show_login_loans: true,
            workspace_loans: None,
            offers: Ok(vec![]),
            email: full.email.clone(),
            server_time: now,
            accounts: vec![],
            machines: vec![],
            csrf: "preview".into(),
            done: None,
            browser_resets: false,
        };
        let landing = include_str!("dashboard/landing.html")
            .replace(
                "<!-- SERVER -->",
                "'https://claudectl.ue1.staging.plat.sm-svc.com'",
            )
            .replace("<!-- READY_STATE -->", "ok")
            .replace("<!-- READY_LABEL -->", "Account server ready");
        for (name, response) in [
            ("landing", document(&landing, false)),
            ("accounts", document(&render::overview(&full), true)),
            ("empty", document(&render::overview(&empty), true)),
            ("add", page(render::add_page("amir@sawmills.ai", "preview"))),
            (
                "manage",
                page(render::manage_page(
                    "amir@sawmills.ai",
                    "amir3@sawmills.ai",
                    "preview-account",
                    "preview",
                    2,
                    None,
                    true,
                )),
            ),
            (
                "login",
                page(render::login_page(
                    "amir@sawmills.ai",
                    "amir8",
                    false,
                    "https://claude.com/cai/oauth/authorize?code=true",
                    "preview-login",
                    "preview",
                )),
            ),
            (
                "personal-account",
                enrollment::dashboard_error(HttpError {
                    status: StatusCode::FORBIDDEN,
                    reason: "company_identity_required",
                }),
            ),
        ] {
            std::fs::write(dir.join(format!("{name}.html")), body(response).await).unwrap();
        }
    }
}

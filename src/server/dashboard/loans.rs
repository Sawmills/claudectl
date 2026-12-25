//! The browser signs in as a participant. Issuance stays bound to an active
//! machine of the lender, so revocation has the same effect as for CLI loans.
use super::*;
use crate::server::{
    engine::DASHBOARD_MACHINE,
    enrollment::Browser,
    store::{EnrollmentRow, LOAN_REVIEW, Machine as Issuer, StoredAccount, User},
    vault,
};
use serde::{Deserialize, Serialize};

const REVIEW_MS: i64 = 5 * 60 * 1000;

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Destination {
    #[default]
    Login,
    File,
}

#[derive(Deserialize)]
pub(super) struct New {
    account: Option<String>,
    offer: Option<String>,
    request: Option<String>,
    #[serde(default)]
    kind: Destination,
}

pub(super) async fn new(
    State(server): Shared,
    headers: HeaderMap,
    Query(query): Query<New>,
) -> Response {
    let browser = match signed_in(&server, &headers).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    if let Err(response) = fresh_sign_in(&browser) {
        return *response;
    }
    let Ok(machines) = server.store().machines(&browser.user).await else {
        return enrollment::dashboard_error(server.loan_store_error());
    };
    let mut machines: Vec<_> = machines
        .into_iter()
        .filter(|m| !m.revoked && m.id != "shared-service-account")
        .collect();
    machines.sort_by_key(|m| std::cmp::Reverse(m.last_seen_at));
    let issuers: Vec<_> = machines.into_iter().map(|m| m.id).collect();
    match (query.offer, query.request) {
        (Some(offer), Some(request))
            if query.account.is_none() && query.kind == Destination::Login =>
        {
            let reference = offers::RequestRef { offer, request };
            let pending = match reference.pending(&server, &browser).await {
                Ok(pending) => pending,
                Err(error) => return enrollment::dashboard_error(error),
            };
            if let Err(response) = signed_in(&server, &headers).await {
                return *response;
            }
            return page(render::request_page(
                &browser,
                &reference,
                &pending.alias,
                &pending.recipient.email,
                &issuers,
            ));
        }
        (None, None) => {}
        _ => return refuse(&server, StatusCode::BAD_REQUEST, "invalid_loan_destination"),
    }
    let Ok(accounts) = server.store().accounts(&browser.user).await else {
        return enrollment::dashboard_error(server.loan_store_error());
    };
    let choices: Vec<_> = accounts
        .into_iter()
        .map(|a| {
            let selected = query.account.as_deref() == Some(&a.id);
            (selection(&a), a.alias, selected)
        })
        .collect();
    if query.account.is_some() && !choices.iter().any(|c| c.2) {
        return refuse(&server, StatusCode::NOT_FOUND, "account_not_found");
    }
    if let Err(response) = signed_in(&server, &headers).await {
        return *response;
    }
    page(render::lend_page(
        &browser.email,
        &browser.csrf,
        &choices,
        &issuers,
        query.account.as_deref(),
        query.kind == Destination::File,
        server.show_login_loans(&browser.email),
    ))
}

// An alias can be deleted and recreated with the same ID while a form is open.
fn selection(account: &StoredAccount) -> String {
    selection_id(&account.id, &account.incarnation)
}

pub(super) fn selection_id(id: &str, incarnation: &str) -> String {
    format!("{id}.{}", vault::digest(incarnation.as_bytes()))
}

async fn source(
    server: &Server,
    user: &str,
    selection_id: &str,
    machine: &str,
) -> Result<(StoredAccount, Issuer), HttpError> {
    let changed = || server.error(StatusCode::CONFLICT, "loan_account_changed");
    let (id, _) = selection_id.split_once('.').ok_or_else(changed)?;
    let account = server
        .store()
        .account(user, id)
        .await
        .map_err(|_| server.loan_store_error())?
        .filter(|row| selection(row) == selection_id)
        .ok_or_else(changed)?;
    let issuer = server
        .store()
        .loan_issuer(user, machine)
        .await
        .map_err(|_| server.loan_store_error())?
        .ok_or_else(|| server.error(StatusCode::FORBIDDEN, "loan_requires_enrolled_machine"))?;
    Ok((account, issuer))
}

pub(super) async fn verified(
    server: &Server,
    headers: &HeaderMap,
    csrf: &str,
) -> Result<Browser, Box<Response>> {
    let browser = signed_in(server, headers).await?;
    enrollment::check_form(server, headers, &browser, csrf).map_err(enrollment::dashboard_error)?;
    fresh_sign_in(&browser)?;
    Ok(browser)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lend {
    csrf: String,
    account: Option<String>,
    offer: Option<String>,
    request: Option<String>,
    machine: String,
    kind: Destination,
    to: Option<String>,
    duration: String,
}

/// Only an opaque reference reaches the confirmation form. The sealed review
/// is bound to one browser session and consumed once, even across replicas.
#[derive(Serialize, Deserialize)]
struct Review {
    key: String,
    account: String,
    machine: String,
    issuer_hash: String,
    recipient: Option<User>,
    #[serde(default)]
    request: Option<offers::RequestRef>,
    seconds: Option<u64>,
}

// Keep required Review fields off the top level. A downgraded reader
// must fail decoding instead of issuing a grant with different authority.
#[derive(Deserialize)]
#[serde(untagged)]
enum StoredReview {
    Versioned { v: u8, review: Review },
    Legacy(Review),
}

fn review_key(browser: &Browser, id: &str) -> String {
    vault::digest(format!("loan-review\0{}\0{}\0{id}", browser.user, browser.csrf).as_bytes())
}

pub(super) async fn review(
    State(server): Shared,
    headers: HeaderMap,
    Form(form): Form<Lend>,
) -> Response {
    let browser = match verified(&server, &headers, &form.csrf).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    prepare(&server, &browser, form)
        .await
        .unwrap_or_else(enrollment::dashboard_error)
}

async fn prepare(server: &Server, browser: &Browser, form: Lend) -> Result<Response, HttpError> {
    let (selection, recipient, request) =
        match (form.kind, form.account, form.to, form.offer, form.request) {
            (Destination::Login, Some(account), Some(to), None, None) if !to.trim().is_empty() => (
                account,
                Some(server.loan_recipient(to.trim(), &browser.user).await?),
                None,
            ),
            (Destination::File, Some(account), None, None, None) => (account, None, None),
            (Destination::Login, None, None, Some(offer), Some(request)) => {
                let reference = offers::RequestRef { offer, request };
                let pending = reference.pending(server, browser).await?;
                (
                    pending.selection(),
                    Some(pending.recipient),
                    Some(reference),
                )
            }
            _ => return Err(server.error(StatusCode::BAD_REQUEST, "invalid_loan_destination")),
        };
    let (account, issuer) = source(server, &browser.user, &selection, &form.machine).await?;
    let duration = form.duration.trim();
    if duration.len() > 32 {
        return Err(server.error(StatusCode::BAD_REQUEST, "invalid_loan_duration"));
    }
    let seconds = crate::central::loans::duration(duration)
        .map_err(|_| server.error(StatusCode::BAD_REQUEST, "invalid_loan_duration"))?
        .0;
    let id = vault::secret();
    let review = Review {
        key: review_key(browser, &id),
        account: selection,
        request,
        machine: issuer.id,
        issuer_hash: issuer.token_hash,
        recipient,
        seconds,
    };
    let prepared_at = now();
    let row = EnrollmentRow {
        lookup: None,
        sealed: server
            .seal(&serde_json::json!({"v": 1, "review": review}))
            .map_err(|_| server.loan_store_error())?,
        expires_at: prepared_at + REVIEW_MS,
        consumed: false,
    };
    server
        .store()
        .put_loan_review(&review.key, &row, prepared_at)
        .await
        .map_err(|_| server.loan_store_error())?;
    Ok(page(render::review_loan(
        browser,
        server
            .workspace_member(&browser.email, browser.workspace.as_deref())
            .is_some()
            && review.recipient.as_ref().is_none_or(|u| {
                server
                    .workspace_member(&u.email, u.workspace.as_deref())
                    .is_some()
            }),
        &id,
        &account.alias,
        &review.machine,
        review
            .recipient
            .as_ref()
            .map(|u| (u.email.as_str(), u.id.as_str())),
        seconds.map(|_| duration),
    )))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Confirmation {
    csrf: String,
    id: String,
}

pub(super) async fn create(
    State(server): Shared,
    headers: HeaderMap,
    Form(form): Form<Confirmation>,
) -> Response {
    let browser = match verified(&server, &headers, &form.csrf).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    issue(&server, &headers, &browser, &form.id)
        .await
        .unwrap_or_else(enrollment::dashboard_error)
}

async fn issue(
    server: &Server,
    headers: &HeaderMap,
    browser: &Browser,
    id: &str,
) -> Result<Response, HttpError> {
    let key = review_key(browser, id);
    let expired = || server.error(StatusCode::CONFLICT, "loan_review_expired");
    let row = server
        .store()
        .consume_enrollment(LOAN_REVIEW, &key, now())
        .await
        .map_err(|_| server.loan_store_error())?
        .ok_or_else(expired)?;
    let review = match server
        .unseal(&row.sealed)
        .map_err(|_| server.loan_store_error())?
    {
        StoredReview::Versioned { v: 1, review } | StoredReview::Legacy(review) => review,
        StoredReview::Versioned { .. } => return Err(expired()),
    };
    if review.key != key {
        return Err(expired());
    }
    let (account, issuer) = source(server, &browser.user, &review.account, &review.machine).await?;
    if issuer.token_hash != review.issuer_hash {
        return Err(expired());
    }
    let pending = match review.request {
        Some(request) => Some(request.pending(server, browser).await?),
        None => None,
    };
    let recipient = match review.recipient {
        Some(approved) => {
            let current = match &pending {
                Some(pending) => pending.recipient.clone(),
                None => server.loan_recipient(&approved.id, &browser.user).await?,
            };
            if current.id != approved.id || current.email != approved.email {
                return Err(expired());
            }
            Some(current)
        }
        None if pending.is_none() => None,
        None => return Err(expired()),
    };
    let approval = pending.map(|p| p.approve(server, browser)).transpose()?;
    let (loan, token) = server
        .issue_loan(
            &issuer,
            account,
            recipient,
            review.seconds,
            Some((headers, browser)),
            approval.as_ref().map(|a| a.change(browser)),
        )
        .await?;
    if let Some(approval) = approval {
        approval.update.log();
    }
    let Some(token) = token else {
        return Ok(after("lent#loans"));
    };
    // A one-time, non-cacheable attachment. Never embed this value in a URL,
    // HTML, JS, audit event, redirect, or the stored review.
    let disposition = format!(r#"attachment; filename="claudectl-loan-{}.token""#, loan.id);
    Ok((
        [
            ("content-type", "application/octet-stream"),
            ("content-disposition", disposition.as_str()),
            ("cache-control", "no-store"),
            ("x-content-type-options", "nosniff"),
            ("referrer-policy", "no-referrer"),
            (
                "content-security-policy",
                "default-src 'none'; frame-ancestors 'none'",
            ),
        ],
        format!("{token}\n"),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Link {
    csrf: String,
    id: String,
    selection: String,
}

pub(super) async fn link(
    State(server): Shared,
    headers: HeaderMap,
    Form(form): Form<Link>,
) -> Response {
    let browser = match verified(&server, &headers, &form.csrf).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    match server
        .link_loan(
            &browser.user,
            DASHBOARD_MACHINE,
            &form.id,
            &form.selection,
            Some((&headers, &browser)),
        )
        .await
    {
        Ok(()) => after("loan_linked#loans"),
        Err(error) => enrollment::dashboard_error(error),
    }
}

pub(super) async fn end(
    State(server): Shared,
    headers: HeaderMap,
    Form(form): Form<Confirmation>,
) -> Response {
    let browser = match verified(&server, &headers, &form.csrf).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    match server
        .end_loan(
            &browser.user,
            &form.id,
            DASHBOARD_MACHINE,
            Some((&headers, &browser)),
        )
        .await
    {
        Ok(()) => after("loan_ended#loans"),
        Err(error) => enrollment::dashboard_error(error),
    }
}

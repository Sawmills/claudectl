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
    let (Ok(accounts), Ok(machines)) = (
        server.store().accounts(&browser.user).await,
        server.store().machines(&browser.user).await,
    ) else {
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
    let mut machines: Vec<_> = machines
        .into_iter()
        .filter(|m| !m.revoked && m.id != "shared-service-account")
        .collect();
    machines.sort_by_key(|m| std::cmp::Reverse(m.last_seen_at));
    let issuers: Vec<_> = machines.into_iter().map(|m| m.id).collect();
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
    ))
}

// An alias can be deleted and recreated with the same ID while a form is open.
fn selection(account: &StoredAccount) -> String {
    format!(
        "{}.{}",
        account.id,
        vault::digest(account.incarnation.as_bytes())
    )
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

async fn verified(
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
    account: String,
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
    seconds: Option<u64>,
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
    let (account, issuer) = source(server, &browser.user, &form.account, &form.machine).await?;
    let duration = form.duration.trim();
    if duration.len() > 32 {
        return Err(server.error(StatusCode::BAD_REQUEST, "invalid_loan_duration"));
    }
    let seconds = crate::central::loans::duration(duration)
        .map_err(|_| server.error(StatusCode::BAD_REQUEST, "invalid_loan_duration"))?
        .0;
    let recipient = match (form.kind, form.to.as_deref().map(str::trim)) {
        (Destination::Login, Some(to)) if !to.is_empty() => {
            Some(server.loan_recipient(to, &browser.user).await?)
        }
        (Destination::File, None) => None,
        _ => return Err(server.error(StatusCode::BAD_REQUEST, "invalid_loan_destination")),
    };
    let id = vault::secret();
    let review = Review {
        key: review_key(browser, &id),
        account: form.account,
        machine: issuer.id,
        issuer_hash: issuer.token_hash,
        recipient,
        seconds,
    };
    let prepared_at = now();
    let row = EnrollmentRow {
        lookup: None,
        sealed: server
            .seal(&review)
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
        &browser.email,
        &browser.csrf,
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
    let review: Review = server
        .unseal(&row.sealed)
        .map_err(|_| server.loan_store_error())?;
    if review.key != key {
        return Err(expired());
    }
    let (account, issuer) = source(server, &browser.user, &review.account, &review.machine).await?;
    if issuer.token_hash != review.issuer_hash {
        return Err(expired());
    }
    let recipient = match review.recipient {
        Some(approved) => {
            let current = server.loan_recipient(&approved.id, &browser.user).await?;
            if current.id != approved.id || current.email != approved.email {
                return Err(expired());
            }
            Some(current)
        }
        None => None,
    };
    let (loan, token) = server
        .issue_loan(
            &issuer,
            account,
            recipient,
            review.seconds,
            Some((headers, browser)),
        )
        .await?;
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

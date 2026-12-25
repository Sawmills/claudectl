//! Workspace offers are public to members. Requests stay private to the two
//! participants. Only confirming a reviewed loan can approve a request.
use super::*;
use crate::server::{
    audit,
    enrollment::Browser,
    store::{
        EnrollmentRow, ListedOffer, OfferChange, OfferWrite, User, WORKSPACE_OFFER, request_key,
    },
    vault,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Serialize, Deserialize)]
struct Offer {
    id: String,
    domain: String,
    owner: String,
    account: String,
    incarnation: String,
}

// Bind each sealed request to its routing columns as well as its random ID.
#[derive(Serialize, Deserialize)]
struct StoredRequest {
    offer: String,
    requester: String,
    #[serde(flatten)]
    request: Request,
}

struct Listing {
    offer: Offer,
    row: EnrollmentRow,
    email: String,
    alias: String,
    requests: Vec<(StoredRequest, Vec<u8>)>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Request {
    pub id: String,
    #[serde(rename = "created_seconds")]
    pub created: i64,
    pub status: Status,
}

#[derive(Serialize, Deserialize, PartialEq)]
pub(super) enum Status {
    Pending,
    Approved,
    // Legacy status-only replies never created a loan.
    Handled,
    Declined,
}

/// Only the owner sees incoming requests. A member sees only their own.
pub(super) struct Card {
    pub id: String,
    pub alias: String,
    pub email: String,
    pub role: Role,
}
pub(super) enum Role {
    Owner(Vec<(String, Request)>),
    Member(Option<Request>),
}

pub(super) enum Control {
    Open(String),
    Close(String),
    Unavailable,
}

fn changed(server: &Server) -> HttpError {
    server.error(StatusCode::CONFLICT, "offer_changed")
}
fn missing(server: &Server) -> HttpError {
    server.error(StatusCode::NOT_FOUND, "offer_unavailable")
}

fn decode(
    server: &Server,
    domain: &str,
    listing: ListedOffer,
) -> Result<Option<Listing>, HttpError> {
    let offer: Offer = server
        .unseal(&listing.row.sealed)
        .map_err(|_| server.loan_store_error())?;
    if Some(&offer.id) != listing.row.lookup.as_ref() || offer.account != listing.account {
        return Err(server.loan_store_error());
    }
    // A recreated alias, a different owner or a changed workspace cannot inherit an offer.
    if offer.incarnation != listing.incarnation
        || offer.owner != listing.owner
        || !offer.domain.eq_ignore_ascii_case(domain)
    {
        return Ok(None);
    }
    let mut requests = Vec::with_capacity(listing.requests.len());
    for (key, sealed) in listing.requests {
        let stored: StoredRequest = server
            .unseal(&sealed)
            .map_err(|_| server.loan_store_error())?;
        if stored.offer != offer.id || key != request_key(&offer.id, &stored.requester) {
            return Err(server.loan_store_error());
        }
        requests.push((stored, sealed));
    }
    Ok(Some(Listing {
        offer,
        row: listing.row,
        email: listing.email,
        alias: listing.alias,
        requests,
    }))
}

pub(super) async fn cards(server: &Server, browser: &Browser) -> Result<Vec<Card>, HttpError> {
    let Some(workspace) = server.workspace_member(&browser.email, browser.workspace.as_deref())
    else {
        return Ok(vec![]);
    };
    let listings = server
        .store()
        .offers(&workspace.domain, None, &browser.user)
        .await
        .map_err(|_| server.loan_store_error())?;
    let mut offers = Vec::new();
    for listing in listings {
        if let Some(listing) = decode(server, &workspace.domain, listing)? {
            offers.push(listing);
        }
    }
    // Requests follow stable subjects, including when a member changes email.
    let ids: Vec<_> = offers
        .iter()
        .filter(|l| l.offer.owner == browser.user)
        .flat_map(|l| &l.requests)
        .filter(|(r, _)| r.request.status == Status::Pending)
        .map(|(r, _)| r.requester.as_str())
        .collect();
    let emails = if ids.is_empty() {
        BTreeMap::new()
    } else {
        server
            .store()
            .enabled_emails(&ids, &workspace.domain)
            .await
            .map_err(|_| server.loan_store_error())?
    };
    let mut cards = vec![];
    for listing in offers {
        let role = if listing.offer.owner == browser.user {
            let mut pending: Vec<_> = listing
                .requests
                .into_iter()
                .filter(|(r, _)| r.request.status == Status::Pending)
                .filter_map(|(r, _)| {
                    let email = emails.get(&r.requester)?;
                    Some((email.clone(), r.request))
                })
                .collect();
            pending.sort_by_key(|(_, r)| r.created);
            Role::Owner(pending)
        } else {
            Role::Member(
                listing
                    .requests
                    .into_iter()
                    .find(|(r, _)| r.requester == browser.user)
                    .map(|(r, _)| r.request),
            )
        };
        cards.push(Card {
            id: listing.offer.id,
            alias: listing.alias,
            email: listing.email,
            role,
        });
    }
    cards.sort_by(|a, b| a.email.cmp(&b.email).then(a.alias.cmp(&b.alias)));
    Ok(cards)
}

/// A stale Manage tab must not reopen a closed offer or target a replacement.
fn version(incarnation: &str, prior: Option<&EnrollmentRow>) -> String {
    let last = prior.and_then(|r| r.lookup.as_deref()).unwrap_or_default();
    vault::digest(format!("workspace-offer\0{incarnation}\0{last}").as_bytes())
}

async fn own_listing(
    server: &Server,
    browser: &Browser,
    account: &str,
) -> Result<(String, Option<EnrollmentRow>), HttpError> {
    let account = server
        .store()
        .account(&browser.user, account)
        .await
        .map_err(|_| server.loan_store_error())?
        .ok_or_else(|| missing(server))?;
    let prior = server
        .store()
        .enrollment(
            WORKSPACE_OFFER,
            &account.id,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .map_err(|_| server.loan_store_error())?;
    Ok((account.incarnation, prior))
}

pub(super) async fn control(server: &Server, browser: &Browser, account: &str) -> Option<Control> {
    let workspace = server.workspace_member(&browser.email, browser.workspace.as_deref())?;
    let Ok((incarnation, prior)) = own_listing(server, browser, account).await else {
        return Some(Control::Unavailable);
    };
    if let Some(row) = &prior
        && !row.consumed
    {
        let Ok(offer) = server.unseal::<Offer>(&row.sealed) else {
            return Some(Control::Unavailable);
        };
        if offer.account == account
            && offer.incarnation == incarnation
            && offer.owner == browser.user
            && offer.domain.eq_ignore_ascii_case(&workspace.domain)
            && row.lookup.as_ref() == Some(&offer.id)
        {
            return Some(Control::Close(offer.id));
        }
    }
    Some(Control::Open(version(&incarnation, prior.as_ref())))
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Action {
    Open,
    Close,
    Request,
    Withdraw,
    Decline,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FormData {
    csrf: String,
    action: Action,
    target: String,
    version: Option<String>,
    request: Option<String>,
}

pub(super) async fn change(
    State(server): Shared,
    headers: HeaderMap,
    Form(input): Form<FormData>,
) -> Response {
    let browser = match loans::verified(&server, &headers, &input.csrf).await {
        Ok(browser) => browser,
        Err(response) => return *response,
    };
    match apply(&server, &headers, &browser, input).await {
        Ok(done) => after(done),
        Err(error) => enrollment::dashboard_error(error),
    }
}

async fn apply(
    server: &Server,
    headers: &HeaderMap,
    browser: &Browser,
    input: FormData,
) -> Result<&'static str, HttpError> {
    let workspace = server
        .workspace_member(&browser.email, browser.workspace.as_deref())
        .ok_or_else(|| missing(server))?;
    let (offer, prior, email, requests) = if matches!(input.action, Action::Open) {
        let (incarnation, prior) = own_listing(server, browser, &input.target).await?;
        if input.version.as_deref() != Some(&version(&incarnation, prior.as_ref())) {
            return Err(changed(server));
        }
        if let Some(row) = &prior
            && !row.consumed
        {
            let old: Offer = server
                .unseal(&row.sealed)
                .map_err(|_| server.loan_store_error())?;
            if old.incarnation == incarnation && old.domain.eq_ignore_ascii_case(&workspace.domain)
            {
                return Err(changed(server));
            }
        }
        (
            Offer {
                id: vault::secret()[..24].into(),
                domain: workspace.domain.clone(),
                owner: browser.user.clone(),
                account: input.target.clone(),
                incarnation,
            },
            prior,
            browser.email.clone(),
            Vec::new(),
        )
    } else {
        let listing = listing(server, browser, &workspace.domain, &input.target).await?;
        (
            listing.offer,
            Some(listing.row),
            listing.email,
            listing.requests,
        )
    };
    let owner = offer.owner == browser.user;
    let mut target = offer.id.clone();
    let (operation, write) = match input.action {
        Action::Open => {
            let sealed = server.seal(&offer).map_err(|_| server.loan_store_error())?;
            (
                "offer_opened",
                OfferWrite::Listing(offer.row(sealed, false)),
            )
        }
        Action::Close if owner => (
            "offer_closed",
            OfferWrite::Listing(offer.row(Vec::new(), true)),
        ),
        Action::Request if !owner => {
            target = vault::secret()[..24].into();
            let stored = StoredRequest {
                offer: offer.id.clone(),
                requester: browser.user.clone(),
                request: Request {
                    id: target.clone(),
                    created: chrono::Utc::now().timestamp(),
                    status: Status::Pending,
                },
            };
            (
                "access_requested",
                offer.write_request(server, stored, None)?,
            )
        }
        Action::Withdraw if !owner => {
            target = input.request.ok_or_else(|| missing(server))?;
            let (_, sealed) = requests
                .into_iter()
                .find(|(r, _)| r.requester == browser.user && r.request.id == target)
                .ok_or_else(|| missing(server))?;
            (
                "request_removed",
                OfferWrite::Request {
                    requester: browser.user.clone(),
                    expected: Some(sealed),
                    row: offer.row(Vec::new(), true),
                },
            )
        }
        Action::Decline if owner => {
            target = input.request.ok_or_else(|| missing(server))?;
            let (mut stored, sealed) = requests
                .into_iter()
                .find(|(r, _)| r.request.id == target && r.request.status == Status::Pending)
                .ok_or_else(|| missing(server))?;
            stored.request.status = Status::Declined;
            (
                "request_declined",
                offer.write_request(server, stored, Some(sealed))?,
            )
        }
        _ => return Err(missing(server)),
    };
    let update = update(server, browser, &offer, operation, &target, write)?;
    server.check_loan_session(headers, browser).await?;
    let wrote = server
        .store()
        .change_offer(OfferChange {
            account: &offer.account,
            incarnation: &offer.incarnation,
            owner: &offer.owner,
            email: &email,
            member: &browser.user,
            member_email: &browser.email,
            domain: &offer.domain,
            prior: prior.as_ref(),
            write: &update.write,
            audit: &update.audit,
        })
        .await
        .map_err(|e| {
            let reason = if e.is::<audit::AuditUnavailable>() {
                "audit_unavailable"
            } else {
                "loan_store_unavailable"
            };
            server.error(StatusCode::SERVICE_UNAVAILABLE, reason)
        })?;
    if !wrote {
        return Err(changed(server));
    }
    update.log();
    Ok(operation)
}

async fn listing(
    server: &Server,
    browser: &Browser,
    domain: &str,
    id: &str,
) -> Result<Listing, HttpError> {
    let mut listings = server
        .store()
        .offers(domain, Some(id), &browser.user)
        .await
        .map_err(|_| server.loan_store_error())?;
    if listings.len() != 1 {
        return Err(missing(server));
    }
    let listing = listings.pop().expect("one listing");
    decode(server, domain, listing)?.ok_or_else(|| missing(server))
}

impl Offer {
    fn row(&self, sealed: Vec<u8>, consumed: bool) -> EnrollmentRow {
        EnrollmentRow {
            lookup: Some(self.id.clone()),
            sealed,
            expires_at: i64::MAX,
            consumed,
        }
    }

    fn write_request(
        &self,
        server: &Server,
        stored: StoredRequest,
        expected: Option<Vec<u8>>,
    ) -> Result<OfferWrite, HttpError> {
        let sealed = server
            .seal(&stored)
            .map_err(|_| server.loan_store_error())?;
        Ok(OfferWrite::Request {
            requester: stored.requester,
            expected,
            row: self.row(sealed, false),
        })
    }
}

/// The confirmation form cannot choose a different destination or source.
#[derive(Serialize, Deserialize)]
pub(super) struct RequestRef {
    pub offer: String,
    pub request: String,
}

pub(super) struct Pending {
    offer: Offer,
    prior: EnrollmentRow,
    stored: StoredRequest,
    expected: Vec<u8>,
    pub alias: String,
    pub recipient: User,
}

impl RequestRef {
    pub async fn pending(&self, server: &Server, browser: &Browser) -> Result<Pending, HttpError> {
        let workspace = server
            .workspace_member(&browser.email, browser.workspace.as_deref())
            .ok_or_else(|| missing(server))?;
        let listing = listing(server, browser, &workspace.domain, &self.offer).await?;
        if listing.offer.owner != browser.user {
            return Err(missing(server));
        }
        let (stored, expected) = listing
            .requests
            .into_iter()
            .find(|(r, _)| r.request.id == self.request && r.request.status == Status::Pending)
            .ok_or_else(|| changed(server))?;
        let recipient = server
            .loan_recipient(&stored.requester, &browser.user)
            .await?;
        server
            .workspace_member(&recipient.email, recipient.workspace.as_deref())
            .ok_or_else(|| missing(server))?;
        Ok(Pending {
            offer: listing.offer,
            prior: listing.row,
            stored,
            expected,
            alias: listing.alias,
            recipient,
        })
    }
}

impl Pending {
    pub fn selection(&self) -> String {
        loans::selection_id(&self.offer.account, &self.offer.incarnation)
    }

    pub fn approve(mut self, server: &Server, browser: &Browser) -> Result<Approval, HttpError> {
        self.stored.request.status = Status::Approved;
        let target = self.stored.request.id.clone();
        let write = self
            .offer
            .write_request(server, self.stored, Some(self.expected))?;
        let update = update(
            server,
            browser,
            &self.offer,
            "request_approved",
            &target,
            write,
        )?;
        Ok(Approval {
            offer: self.offer,
            prior: self.prior,
            recipient: self.recipient,
            update,
        })
    }
}

pub(super) struct Approval {
    offer: Offer,
    prior: EnrollmentRow,
    recipient: User,
    pub update: Update,
}

impl Approval {
    pub fn change<'a>(&'a self, browser: &'a Browser) -> OfferChange<'a> {
        OfferChange {
            account: &self.offer.account,
            incarnation: &self.offer.incarnation,
            owner: &self.offer.owner,
            email: &browser.email,
            member: &self.recipient.id,
            member_email: &self.recipient.email,
            domain: &self.offer.domain,
            prior: Some(&self.prior),
            write: &self.update.write,
            audit: &self.update.audit,
        }
    }
}

pub(super) struct Update {
    write: OfferWrite,
    audit: Vec<u8>,
    event: serde_json::Value,
}

impl Update {
    pub fn log(&self) {
        eprintln!("{}", serde_json::json!({"audit": self.event}));
    }
}

fn update(
    server: &Server,
    browser: &Browser,
    offer: &Offer,
    operation: &'static str,
    target: &str,
    write: OfferWrite,
) -> Result<Update, HttpError> {
    let actor = format!("dashboard:{}", browser.email);
    let event = audit::line(&audit::Event {
        operation,
        machine: "dashboard",
        account: &offer.account,
        result: "ok",
        rotated: None,
        target: Some(target),
        reason: None,
        actor: Some(&actor),
    })
    .map_err(|_| server.error(StatusCode::SERVICE_UNAVAILABLE, "audit_unavailable"))?;
    let audit = server
        .seal(&event)
        .map_err(|_| server.error(StatusCode::SERVICE_UNAVAILABLE, "audit_unavailable"))?;
    Ok(Update {
        write,
        audit,
        event,
    })
}

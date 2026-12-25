//! A private loan is authenticated by a file. A named loan is addressed as
//! loan-<id> and authenticated by the recipient's existing enrolled machine.
//! Neither mechanism creates a second refresh grant or changes account ownership.
use super::*;
use crate::central::loans::{PREFIX, Summary, borrowed_id, deadline};
use crate::server::fs::validate_alias;
use store::{EnrollmentRow, StoredAccount, User};

const KIND: &str = "personal_loan";

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn recipient_key(user: &str, id: &str) -> String {
    format!("{user}:{id}")
}

#[derive(serde::Serialize, Deserialize)]
struct Loan {
    summary: Summary,
    user: String,
    issuer_hash: String,
    incarnation: String,
    key: String,
    // A recipient can discover a loan without a secret. Publish only after audit.
    #[serde(default)]
    pending: bool,
}

impl Loan {
    fn expires_at(&self) -> i64 {
        self.summary.expires_at.unwrap_or(i64::MAX)
    }

    fn incoming(&self, user: &str) -> bool {
        self.summary.to_user_id.as_deref() == Some(user)
    }
}

/// A loan catalog includes every grant, but one entry per borrowed account.
/// Only the server uses the source identifiers to look up cached usage.
pub(in crate::server) struct LoanListing {
    pub summaries: Vec<Summary>,
    pub borrowed: Vec<Borrowed>,
}

pub(in crate::server) struct Borrowed {
    row: StoredAccount,
    alias: String,
    id: String,
}

impl Borrowed {
    pub(in crate::server) fn id(&self) -> &str {
        &self.id
    }

    // Listing or ending loans does not need to open the lender's grant.
    pub(super) fn account(self, server: &Server) -> Result<engine::Account, HttpError> {
        let mut account = server
            .engine
            .account_summary(self.row)
            .map_err(|e| server.engine_error(&e, "registry_unavailable"))?;
        account.alias = self.alias;
        account.account_id = format!("loan-{}", self.id);
        Ok(account)
    }

    /// Read only the selected account's cached usage. Recheck the original
    /// grant after the read so a return or a replacement account wins.
    pub(in crate::server) async fn dashboard(
        self,
        server: &Server,
        user: &str,
    ) -> Result<Option<(engine::Account, engine::Usage)>, HttpError> {
        let usage = server
            .engine
            .usage(&self.row.user, &self.row.id, true)
            .await
            .unwrap_or_else(|_| {
                server.error(StatusCode::SERVICE_UNAVAILABLE, "usage_unavailable");
                Default::default()
            });
        let key = recipient_key(user, &self.id);
        let Some(row) = server
            .store()
            .enrollment(KIND, &key, now())
            .await
            .map_err(|_| server.loan_store_error())?
            .filter(|row| !row.consumed)
        else {
            return Ok(None);
        };
        let loan = server.decode_loan(&key, &row)?;
        if loan.pending
            || !loan.incoming(user)
            || loan.incarnation != self.row.incarnation
            || loan.user != self.row.user
            || loan.summary.account_id != self.row.id
            || server.source(&loan, true).await?.is_none()
        {
            return Ok(None);
        }
        Ok(Some((self.account(server)?, usage)))
    }
}

pub(super) struct Caller {
    pub id: String,
    /// The engine always operates in the account owner's vault.
    pub user: String,
    pub account: Option<StoredAccount>,
    /// The client validates token responses against its own login and requested ID.
    pub borrowed_by: Option<String>,
}

impl Caller {
    pub fn source_id<'a>(&'a self, requested: &'a str) -> &'a str {
        self.account.as_ref().map_or(requested, |a| &a.id)
    }
}

impl Server {
    pub(in crate::server) fn loan_store_error(&self) -> HttpError {
        self.error(StatusCode::SERVICE_UNAVAILABLE, "loan_store_unavailable")
    }

    fn decode_loan(&self, key: &str, row: &EnrollmentRow) -> Result<Loan, HttpError> {
        let loan: Loan = self
            .unseal(&row.sealed)
            .map_err(|_| self.loan_store_error())?;
        let route_matches = match &loan.summary.to_user_id {
            Some(user) => {
                key == recipient_key(user, &loan.summary.id)
                    && user != &loan.user
                    && loan.summary.borrowed_as.is_some()
            }
            None => !key.contains(':') && loan.summary.borrowed_as.is_none(),
        };
        if !route_matches
            || loan.key != key
            || Some(&loan.user) != row.lookup.as_ref()
            || loan.expires_at() != row.expires_at
        {
            return Err(self.loan_store_error());
        }
        Ok(loan)
    }

    async fn enrolled(&self, headers: &HeaderMap) -> Result<Machine, HttpError> {
        let machine = self.authorize(headers).await?;
        if machine.id == "shared-service-account" {
            return Err(self.error(StatusCode::FORBIDDEN, "loan_requires_enrolled_machine"));
        }
        Ok(machine)
    }

    pub(in crate::server) async fn loan_recipient(
        &self,
        to: &str,
        owner: &str,
    ) -> Result<User, HttpError> {
        let missing = || self.error(StatusCode::NOT_FOUND, "loan_user_unavailable");
        let user = if to.contains('@') {
            if !self.allowed(to) {
                return Err(missing());
            }
            let mut users = self
                .store()
                .users_by_email(to)
                .await
                .map_err(|_| self.loan_store_error())?;
            if users.len() > 1 {
                return Err(self.error(StatusCode::CONFLICT, "loan_user_ambiguous"));
            }
            users.pop()
        } else {
            self.store()
                .user(to)
                .await
                .map_err(|_| self.loan_store_error())?
        }
        .filter(|u| u.enabled && self.allowed(&u.email))
        .ok_or_else(missing)?;
        if user.id == owner {
            return Err(self.error(StatusCode::BAD_REQUEST, "loan_same_user"));
        }
        Ok(user)
    }

    /// Capture the display name once. Authority always follows stable user IDs.
    async fn borrowed_name(&self, owner: &User, alias: &str) -> Result<String, HttpError> {
        let name = owner.email.split('@').next().unwrap_or_default();
        let unique_name = self.allowed.iter().all(|email| {
            email.eq_ignore_ascii_case(&owner.email)
                || !email
                    .split('@')
                    .next()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
        });
        // Manual enrollment and SSO can assign different IDs to the same email.
        let users = self
            .store()
            .users_by_email(&owner.email)
            .await
            .map_err(|_| self.loan_store_error())?;
        let label = if unique_name
            && matches!(users.as_slice(), [only] if only.id == owner.id)
            && !name.starts_with('-')
            && validate_alias(name).is_ok()
        {
            name.to_ascii_lowercase()
        } else {
            owner.id.clone()
        };
        Ok(format!("{label}/{alias}"))
    }

    /// Recheck the issuing machine, current owner, allow list, and original account.
    async fn source(&self, loan: &Loan, listing: bool) -> Result<Option<StoredAccount>, HttpError> {
        let issuer = match self.check_machine(&loan.issuer_hash).await {
            Ok(issuer) => issuer,
            Err(e) if listing && e.status.is_client_error() => return Ok(None),
            Err(e) => return Err(self.error(e.status, e.reason)),
        };
        if issuer.id != loan.summary.issued_by || issuer.user != loan.user {
            return Ok(None);
        }
        Ok(self
            .store()
            .account(&loan.user, &loan.summary.account_id)
            .await
            .map_err(|_| self.loan_store_error())?
            .filter(|a| a.incarnation == loan.incarnation && loan.expires_at() > now()))
    }

    pub(super) async fn account_caller(
        &self,
        headers: &HeaderMap,
        requested: Option<&str>,
    ) -> Result<Caller, HttpError> {
        let token = self.bearer(headers)?;
        let (key, borrower) = if token.starts_with(PREFIX) {
            (vault::digest(token.as_bytes()), None)
        } else if let Some(id) = requested.and_then(borrowed_id) {
            let machine = self.enrolled(headers).await?;
            (recipient_key(&machine.user, id), Some(machine))
        } else {
            let machine = self.authorize(headers).await?;
            return Ok(Caller {
                id: machine.id,
                user: machine.user,
                account: None,
                borrowed_by: None,
            });
        };
        let denied = || self.error(StatusCode::UNAUTHORIZED, "loan_inactive");
        let row = self
            .store()
            .enrollment(KIND, &key, now())
            .await
            .map_err(|_| self.loan_store_error())?
            .filter(|r| !r.consumed)
            .ok_or_else(denied)?;
        let loan = self.decode_loan(&key, &row)?;
        if loan.pending || loan.summary.to_user_id.as_ref() != borrower.as_ref().map(|m| &m.user) {
            return Err(denied());
        }
        if borrower.is_none() && requested.is_some_and(|id| id != loan.summary.account_id) {
            return Err(self.error(StatusCode::FORBIDDEN, "loan_account_only"));
        }
        let account = self.source(&loan, false).await?.ok_or_else(denied)?;
        Ok(Caller {
            id: borrower
                .as_ref()
                .map_or_else(|| format!("loan-{}", loan.summary.id), |m| m.id.clone()),
            user: loan.user,
            account: Some(account),
            borrowed_by: borrower.map(|m| m.user),
        })
    }

    async fn participant_loans(
        &self,
        user: &str,
        incoming_only: bool,
    ) -> Result<Vec<Loan>, HttpError> {
        let rows = self
            .store()
            .active_loans(KIND, user, incoming_only, now())
            .await
            .map_err(|_| self.loan_store_error())?;
        let mut loans = Vec::new();
        for (key, row) in rows {
            let loan = self.decode_loan(&key, &row)?;
            if !loan.pending && (loan.incoming(user) || (!incoming_only && loan.user == user)) {
                loans.push(loan);
            }
        }
        Ok(loans)
    }

    pub(in crate::server) async fn loan_listing(
        &self,
        user: &str,
        incoming_only: bool,
    ) -> Result<LoanListing, HttpError> {
        let mut grants = self.participant_loans(user, incoming_only).await?;
        // Prefer the longest-lived grant for the account selector. Each grant
        // remains independently visible and revocable in the loan list.
        grants.sort_by(|a, b| {
            b.expires_at()
                .cmp(&a.expires_at())
                .then(a.summary.id.cmp(&b.summary.id))
        });
        let mut accounts = BTreeMap::new();
        let mut summaries = Vec::new();
        for loan in grants {
            if incoming_only && accounts.contains_key(&loan.summary.account_id) {
                continue;
            }
            let Some(row) = self.source(&loan, true).await? else {
                continue;
            };
            let incoming = loan.incoming(user);
            let mut summary = loan.summary;
            if incoming {
                summary.borrowed = true;
                summary.account_id = format!("loan-{}", summary.id);
                summary.issued_by.clear();
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    accounts.entry(row.id.clone())
                {
                    entry.insert(Borrowed {
                        row,
                        alias: summary
                            .borrowed_as
                            .clone()
                            .ok_or_else(|| self.loan_store_error())?,
                        id: summary.id.clone(),
                    });
                }
            }
            summaries.push(summary);
        }
        let mut borrowed: Vec<_> = accounts.into_values().collect();
        borrowed.sort_by(|a, b| a.alias.cmp(&b.alias));
        summaries.sort_by_key(|loan| loan.expires_at.unwrap_or(i64::MAX));
        Ok(LoanListing {
            summaries,
            borrowed,
        })
    }

    async fn loan_audit(
        &self,
        operation: &'static str,
        machine: &str,
        loan: &Summary,
        actor: Option<&str>,
    ) -> Result<(), HttpError> {
        self.audit(&audit::Event {
            operation,
            machine,
            account: &loan.account_id,
            result: "ok",
            target: Some(&loan.id),
            rotated: None,
            reason: None,
            actor,
        })
        .await
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lend {
    account_id: String,
    identity: engine::Identity,
    duration_seconds: Option<u64>,
    to: Option<String>,
}

pub(super) async fn lend(
    State(server): Shared,
    headers: HeaderMap,
    input: Body<Lend>,
) -> Result<Response, HttpError> {
    let owner = server.enrolled(&headers).await?;
    let input = body(&server, input)?;
    let account = server
        .store()
        .account(&owner.user, &input.account_id)
        .await
        .map_err(|_| server.loan_store_error())?
        .ok_or_else(|| server.error(StatusCode::NOT_FOUND, "account_not_found"))?;
    if input.identity.account_uuid != account.account_uuid
        || input.identity.organization_uuid != account.organization_uuid
    {
        return Err(server.error(StatusCode::CONFLICT, "loan_account_changed"));
    }
    let recipient = match input.to {
        Some(to) => Some(server.loan_recipient(&to, &owner.user).await?),
        None => None,
    };
    let (summary, token) = server
        .issue_loan(&owner, account, recipient, input.duration_seconds, None)
        .await?;
    let mut reply = json!({"loan":summary});
    if let Some(token) = token {
        reply["token"] = json!(token);
    }
    Ok(private(reply))
}

impl Server {
    async fn check_loan_session(
        &self,
        headers: &HeaderMap,
        browser: &enrollment::Browser,
    ) -> Result<(), HttpError> {
        enrollment::browser_session(self, headers)
            .await?
            .filter(|current| {
                current.user == browser.user
                    && current.csrf == browser.csrf
                    && enrollment::recent_sign_in(current.signed_in_at, now())
            })
            .map(|_| ())
            .ok_or_else(|| self.error(StatusCode::UNAUTHORIZED, "session_expired"))
    }

    pub(in crate::server) async fn issue_loan(
        &self,
        owner: &Machine,
        account: StoredAccount,
        recipient: Option<User>,
        duration_seconds: Option<u64>,
        browser: Option<(&HeaderMap, &enrollment::Browser)>,
    ) -> Result<(Summary, Option<String>), HttpError> {
        if account.user != owner.user || browser.is_some_and(|(_, b)| b.user != owner.user) {
            return Err(self.error(StatusCode::NOT_FOUND, "account_not_found"));
        }
        let expires_at = duration_seconds
            .map(|seconds| {
                deadline(seconds, now())
                    .ok_or_else(|| self.error(StatusCode::BAD_REQUEST, "invalid_loan_duration"))
            })
            .transpose()?;
        let id = vault::secret()[..24].to_owned();
        let mut summary = Summary {
            id,
            alias: account.alias,
            account_id: account.id,
            issued_by: owner.id.clone(),
            expires_at,
            from: None,
            to: None,
            to_user_id: None,
            borrowed_as: None,
            borrowed: false,
        };
        let (key, token) = if let Some(recipient) = recipient {
            let lender = self
                .store()
                .user(&owner.user)
                .await
                .map_err(|_| self.loan_store_error())?
                .ok_or_else(|| self.loan_store_error())?;
            summary.borrowed_as = Some(self.borrowed_name(&lender, &summary.alias).await?);
            summary.from = Some(lender.email);
            summary.to = Some(recipient.email);
            let key = recipient_key(&recipient.id, &summary.id);
            summary.to_user_id = Some(recipient.id);
            (key, None)
        } else {
            let token = format!("{PREFIX}{}", vault::secret());
            (vault::digest(token.as_bytes()), Some(token))
        };
        let mut loan = Loan {
            summary,
            user: owner.user.clone(),
            issuer_hash: owner.token_hash.clone(),
            incarnation: account.incarnation,
            key: key.clone(),
            pending: token.is_none(),
        };
        let row = EnrollmentRow {
            lookup: Some(owner.user.clone()),
            sealed: self.seal(&loan).map_err(|_| self.loan_store_error())?,
            expires_at: loan.expires_at(),
            consumed: false,
        };
        self.store()
            .put_enrollment(KIND, &key, &row)
            .await
            .map_err(|_| self.loan_store_error())?;
        let publish = async {
            let actor = browser.map(|(_, b)| format!("dashboard:{}", b.email));
            self.loan_audit("loan_create", &owner.id, &loan.summary, actor.as_deref())
                .await?;
            self.source(&loan, false)
                .await?
                .ok_or_else(|| self.error(StatusCode::CONFLICT, "loan_account_changed"))?;
            if let Some((headers, b)) = browser {
                self.check_loan_session(headers, b).await?;
            }
            if loan.pending {
                loan.pending = false;
                let sealed = self.seal(&loan).map_err(|_| self.loan_store_error())?;
                if !self
                    .store()
                    .swap_enrollment(KIND, &key, &row.sealed, &sealed)
                    .await
                    .map_err(|_| self.loan_store_error())?
                {
                    return Err(self.loan_store_error());
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = publish {
            let _ = self.store().consume_enrollment(KIND, &key, now()).await;
            return Err(error);
        }
        Ok((loan.summary, token))
    }

    pub(in crate::server) async fn end_loan(
        &self,
        user: &str,
        id: &str,
        machine: &str,
        browser: Option<(&HeaderMap, &enrollment::Browser)>,
    ) -> Result<(), HttpError> {
        let missing = || self.error(StatusCode::NOT_FOUND, "loan_not_found");
        let loan = self
            .participant_loans(user, false)
            .await?
            .into_iter()
            .find(|loan| loan.summary.id == id)
            .ok_or_else(missing)?;
        let actor = if let Some((headers, b)) = browser {
            if b.user != user {
                return Err(missing());
            }
            self.check_loan_session(headers, b).await?;
            Some(format!("dashboard:{}", b.email))
        } else {
            None
        };
        self.store()
            .consume_enrollment(KIND, &loan.key, now())
            .await
            .map_err(|_| self.loan_store_error())?
            .ok_or_else(missing)?;
        self.loan_audit("loan_end", machine, &loan.summary, actor.as_deref())
            .await
    }
}

pub(super) async fn list(State(server): Shared, headers: HeaderMap) -> Result<Response, HttpError> {
    let machine = server.enrolled(&headers).await?;
    Ok(private(
        server.loan_listing(&machine.user, false).await?.summaries,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct End {
    id: String,
}

pub(super) async fn end(
    State(server): Shared,
    headers: HeaderMap,
    input: Body<End>,
) -> Result<Response, HttpError> {
    let machine = server.enrolled(&headers).await?;
    let id = body(&server, input)?.id;
    server
        .end_loan(&machine.user, &id, &machine.id, None)
        .await?;
    Ok(private(json!({"id":id})))
}

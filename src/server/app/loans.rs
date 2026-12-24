//! A personal loan is a revocable session, never an enrolled machine. Only the four
//! account-use endpoints opt in. Even an older server cannot treat it as a machine.
use super::*;
use crate::central::loans::{MAX_SECONDS, PREFIX, Summary};
use store::{EnrollmentRow, StoredAccount};

const KIND: &str = "personal_loan";

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The verifier and the account incarnation stay inside the encrypted session.
#[derive(serde::Serialize, Deserialize)]
struct Loan {
    summary: Summary,
    user: String,
    issuer_hash: String,
    incarnation: String,
    key: String,
}

pub(super) struct Caller {
    pub id: String,
    pub user: String,
    pub account: Option<StoredAccount>,
}

impl Server {
    fn loan_store_error(&self) -> HttpError {
        self.error(StatusCode::SERVICE_UNAVAILABLE, "loan_store_unavailable")
    }

    fn decode_loan(&self, key: &str, row: &EnrollmentRow) -> Result<Loan, HttpError> {
        let loan: Loan = self
            .unseal(&row.sealed)
            .map_err(|_| self.loan_store_error())?;
        if loan.key != key
            || Some(&loan.user) != row.lookup.as_ref()
            || loan.summary.expires_at != row.expires_at
        {
            return Err(self.loan_store_error());
        }
        Ok(loan)
    }

    /// Grant management is restricted to the owner's enrolled machines. Neither a
    /// service job nor a loan can create another loan.
    async fn loan_owner(&self, headers: &HeaderMap) -> Result<Machine, HttpError> {
        let machine = self.authorize(headers).await?;
        if machine.id == "shared-service-account" {
            return Err(self.error(StatusCode::FORBIDDEN, "loan_requires_enrolled_machine"));
        }
        Ok(machine)
    }

    pub(super) async fn account_caller(
        &self,
        headers: &HeaderMap,
        requested: Option<&str>,
    ) -> Result<Caller, HttpError> {
        let token = self.bearer(headers)?;
        if !token.starts_with(PREFIX) {
            let machine = self.authorize(headers).await?;
            return Ok(Caller {
                id: machine.id,
                user: machine.user,
                account: None,
            });
        }
        let key = vault::digest(token.as_bytes());
        let denied = || self.error(StatusCode::UNAUTHORIZED, "loan_inactive");
        let row = self
            .store()
            .enrollment(KIND, &key, now())
            .await
            .map_err(|_| self.loan_store_error())?
            .filter(|r| !r.consumed)
            .ok_or_else(denied)?;
        let loan = self.decode_loan(&key, &row)?;
        if requested.is_some_and(|id| id != loan.summary.account_id) {
            return Err(self.error(StatusCode::FORBIDDEN, "loan_account_only"));
        }
        // Recheck the issuer, its current owner and the SSO allow list every time.
        let issuer = self.authorized_machine(&loan.issuer_hash).await?;
        if issuer.id != loan.summary.issued_by || issuer.user != loan.user {
            return Err(denied());
        }
        let account = self
            .store()
            .account(&loan.user, &loan.summary.account_id)
            .await
            .map_err(|_| self.loan_store_error())?
            .filter(|a| a.incarnation == loan.incarnation && loan.summary.expires_at > now())
            .ok_or_else(denied)?;
        Ok(Caller {
            id: format!("loan-{}", loan.summary.id),
            user: loan.user,
            account: Some(account),
        })
    }

    async fn owner_loans(&self, owner: &str) -> Result<Vec<Loan>, HttpError> {
        self.store()
            .active_enrollments(KIND, owner, now())
            .await
            .map_err(|_| self.loan_store_error())?
            .into_iter()
            .map(|(key, row)| self.decode_loan(&key, &row))
            .collect()
    }

    async fn loan_audit(
        &self,
        operation: &'static str,
        owner: &Machine,
        loan: &Summary,
    ) -> Result<(), HttpError> {
        self.audit(&audit::Event {
            operation,
            machine: &owner.id,
            account: &loan.account_id,
            result: "ok",
            target: Some(&loan.id),
            rotated: None,
            reason: None,
            actor: None,
        })
        .await
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lend {
    account_id: String,
    identity: engine::Identity,
    duration_seconds: u64,
}

pub(super) async fn lend(
    State(server): Shared,
    headers: HeaderMap,
    input: Body<Lend>,
) -> Result<Response, HttpError> {
    let owner = server.loan_owner(&headers).await?;
    let input = body(&server, input)?;
    if !(1..=MAX_SECONDS).contains(&input.duration_seconds) {
        return Err(server.error(StatusCode::BAD_REQUEST, "invalid_loan_duration"));
    }
    let account = server
        .store()
        .account(&owner.user, &input.account_id)
        .await
        .map_err(|_| server.loan_store_error())?
        .ok_or_else(|| server.error(StatusCode::NOT_FOUND, "account_not_found"))?;
    // IDs are alias-based. Reject a replacement between CLI selection and issuance.
    if input.identity.account_uuid != account.account_uuid
        || input.identity.organization_uuid != account.organization_uuid
    {
        return Err(server.error(StatusCode::CONFLICT, "loan_account_changed"));
    }
    let token = format!("{PREFIX}{}", vault::secret());
    let key = vault::digest(token.as_bytes());
    let expires_at = now() + input.duration_seconds as i64 * 1_000;
    let loan = Loan {
        summary: Summary {
            id: vault::secret()[..24].into(),
            alias: account.alias,
            account_id: account.id,
            issued_by: owner.id.clone(),
            expires_at,
        },
        user: owner.user.clone(),
        issuer_hash: owner.token_hash.clone(),
        incarnation: account.incarnation,
        key: key.clone(),
    };
    let row = EnrollmentRow {
        lookup: Some(owner.user.clone()),
        sealed: server.seal(&loan).map_err(|_| server.loan_store_error())?,
        expires_at,
        consumed: false,
    };
    server
        .store()
        .put_enrollment(KIND, &key, &row)
        .await
        .map_err(|_| server.loan_store_error())?;
    if let Err(error) = server
        .loan_audit("loan_create", &owner, &loan.summary)
        .await
    {
        // Never release the bearer on audit failure.
        let _ = server.store().consume_enrollment(KIND, &key, now()).await;
        return Err(error);
    }
    server.loan_owner(&headers).await?;
    Ok(private(json!({"loan":loan.summary,"token":token})))
}

pub(super) async fn list(State(server): Shared, headers: HeaderMap) -> Result<Response, HttpError> {
    let owner = server.loan_owner(&headers).await?;
    let loans = server.owner_loans(&owner.user).await?;
    let machines = server
        .store()
        .machines(&owner.user)
        .await
        .map_err(|_| server.loan_store_error())?;
    let accounts = server
        .store()
        .accounts(&owner.user)
        .await
        .map_err(|_| server.loan_store_error())?;
    let mut active: Vec<_> = loans
        .into_iter()
        .filter(|loan| {
            machines
                .iter()
                .any(|m| !m.revoked && m.id == loan.summary.issued_by)
                && accounts
                    .iter()
                    .any(|a| a.id == loan.summary.account_id && a.incarnation == loan.incarnation)
                && loan.summary.expires_at > now()
        })
        .map(|loan| loan.summary)
        .collect();
    active.sort_by_key(|loan| loan.expires_at);
    Ok(private(active))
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
    let owner = server.loan_owner(&headers).await?;
    let id = body(&server, input)?.id;
    let missing = || server.error(StatusCode::NOT_FOUND, "loan_not_found");
    let loan = server
        .owner_loans(&owner.user)
        .await?
        .into_iter()
        .find(|loan| loan.summary.id == id)
        .ok_or_else(missing)?;
    server
        .store()
        .consume_enrollment(KIND, &loan.key, now())
        .await
        .map_err(|_| server.loan_store_error())?
        .ok_or_else(missing)?;
    server.loan_audit("loan_end", &owner, &loan.summary).await?;
    Ok(private(json!({"id":id})))
}

//! Job files stay scoped to the issuer. Named approvals create a revocable
//! alias for a different login in the recipient's own vault. They never
//! authorize the lender's credentials or usage.
use super::*;
use crate::central::loans::{Login, LoginChoice, PREFIX, Summary, borrowed_id, deadline};
use crate::server::fs::validate_alias;
use store::{EnrollmentRow, LoanEnd, PERSONAL_LOAN as KIND, StoredAccount, User};

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn recipient_key(user: &str, id: &str) -> String {
    // Old servers look up "{user}:{id}" and must never redeem new approvals.
    format!("{user}:own:{id}")
}

#[derive(serde::Serialize, Deserialize)]
struct Loan {
    summary: Summary,
    user: String,
    issuer_hash: String,
    incarnation: String,
    key: String,
    // A workspace grant is valid only in the workspace that issued it. Older
    // named grants continue to require both explicit addresses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<String>,
    // Older servers staged named grants before audit. Never expose a staged row.
    #[serde(default)]
    pending: bool,
    // Hash includes the incarnation so deleting and re-adding a login cannot
    // silently reconnect an approval. Only the recipient can set this once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linked: Option<String>,
}

impl Loan {
    fn compatible(&self, login: &StoredAccount, source: &StoredAccount) -> bool {
        self.incoming(&login.user)
            && self.user != login.user
            && !source.organization_uuid.is_empty()
            && source.organization_uuid == login.organization_uuid
            && !login.account_uuid.is_empty()
            && source.account_uuid != login.account_uuid
    }

    fn expires_at(&self) -> i64 {
        self.summary.expires_at.unwrap_or(i64::MAX)
    }

    fn incoming(&self, user: &str) -> bool {
        self.summary.to_user_id.as_deref() == Some(user)
    }

    fn participant_summary(mut self, user: &str, login: Login) -> Summary {
        if self.incoming(user) {
            self.summary.borrowed = true;
            self.summary.account_id = format!("loan-{}", self.summary.id);
            self.summary.issued_by.clear();
        }
        self.summary.login = Some(login);
        self.summary
    }
}

/// A loan catalog includes every grant, but one entry per borrowed account.
/// The rows projected here belong exclusively to the recipient.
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
        let Some((loan, _, source)) = server.incoming_loan(user, &self.id, true).await? else {
            return Ok(None);
        };
        if !loan.compatible(&self.row, &source)
            || loan.linked.as_deref() != Some(&selection(&self.row))
            || server.linked_login(&loan, &source).await?.is_none()
        {
            return Ok(None);
        }
        Ok(Some((self.account(server)?, usage)))
    }
}

pub(super) struct Caller {
    pub id: String,
    /// For a named alias this is always the authenticated recipient.
    pub user: String,
    pub account: Option<StoredAccount>,
    /// The client validates token responses against its own login and requested ID.
    pub linked: bool,
}

fn selection(row: &StoredAccount) -> String {
    format!("{}.{}", row.id, vault::digest(row.incarnation.as_bytes()))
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
                (key == recipient_key(user, &loan.summary.id)
                    || (key == format!("{user}:{}", loan.summary.id) && loan.linked.is_none()))
                    && user != &loan.user
                    && loan.summary.borrowed_as.is_some()
            }
            None => {
                !key.contains(':') && loan.summary.borrowed_as.is_none() && loan.linked.is_none()
            }
        };
        if loan.summary.login.is_some()
            || !route_matches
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

    pub(in crate::server) fn show_login_loans(&self, email: &str) -> bool {
        self.allowed(email) || self.loan_workspace(email).is_some()
    }

    pub(in crate::server) fn workspace_member<'a>(
        &'a self,
        email: &str,
        provenance: Option<&'a str>,
    ) -> Option<store::WorkspaceScope<'a>> {
        let workspace = self.verified_workspace(email, provenance)?;
        workspace.show_loans.then_some(store::WorkspaceScope {
            domain: &workspace.domain,
            provenance: provenance?,
        })
    }

    fn named_login(&self, user: &User, workspace: Option<&str>) -> bool {
        match workspace {
            None => self.allowed(&user.email),
            Some(domain) => self
                .workspace_member(&user.email, user.workspace.as_deref())
                .is_some_and(|w| w.domain.eq_ignore_ascii_case(domain)),
        }
    }

    // An explicit pair can still lend without a directory. Otherwise require
    // two distinct SSO identities in the same opted-in workspace.
    fn loan_scope(&self, owner: &User, recipient: &User) -> Result<Option<String>, HttpError> {
        let missing = || self.error(StatusCode::NOT_FOUND, "loan_user_unavailable");
        if !owner.enabled || !recipient.enabled {
            return Err(missing());
        }
        if owner.id == recipient.id {
            return Err(self.error(StatusCode::BAD_REQUEST, "loan_same_user"));
        }
        if self.allowed(&owner.email) && self.allowed(&recipient.email) {
            return Ok(None);
        }
        let workspace = self
            .workspace_member(&owner.email, owner.workspace.as_deref())
            .ok_or_else(missing)?;
        if !self.named_login(recipient, Some(workspace.domain)) {
            return Err(missing());
        }
        Ok(Some(workspace.domain.to_owned()))
    }

    async fn loan_user(&self, id: &str) -> Result<User, HttpError> {
        self.store()
            .user(id)
            .await
            .map_err(|_| self.loan_store_error())?
            .ok_or_else(|| self.error(StatusCode::NOT_FOUND, "loan_user_unavailable"))
    }

    pub(in crate::server) async fn loan_recipient(
        &self,
        to: &str,
        owner: &str,
    ) -> Result<User, HttpError> {
        let missing = || self.error(StatusCode::NOT_FOUND, "loan_user_unavailable");
        let owner = self.loan_user(owner).await?;
        let user = if to.contains('@') {
            let explicit = self.allowed(&owner.email) && self.allowed(to);
            let workspace = self
                .workspace_member(&owner.email, owner.workspace.as_deref())
                .is_some()
                && self.loan_workspace(to).is_some();
            if !explicit && !workspace {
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
            users.pop().ok_or_else(missing)?
        } else {
            self.loan_user(to).await?
        };
        self.loan_scope(&owner, &user)?;
        Ok(user)
    }

    async fn eligible_login(&self, user: &str, workspace: Option<&str>) -> Result<bool, HttpError> {
        Ok(self
            .store()
            .user(user)
            .await
            .map_err(|_| self.loan_store_error())?
            .is_some_and(|u| u.enabled && self.named_login(&u, workspace)))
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
        if issuer.id != loan.summary.issued_by
            || issuer.user != loan.user
            || (loan.summary.to_user_id.is_some()
                && !self
                    .eligible_login(&loan.user, loan.workspace.as_deref())
                    .await?)
        {
            return Ok(None);
        }
        Ok(self
            .store()
            .account(&loan.user, &loan.summary.account_id)
            .await
            .map_err(|_| self.loan_store_error())?
            .filter(|a| a.incarnation == loan.incarnation && loan.expires_at() > now()))
    }

    // Reading an approval is never sufficient to use a login. Always recheck
    // the participants, policy, issuer and original listing before resolving it.
    async fn incoming_loan(
        &self,
        user: &str,
        id: &str,
        listing: bool,
    ) -> Result<Option<(Loan, EnrollmentRow, StoredAccount)>, HttpError> {
        let key = recipient_key(user, id);
        let Some(row) = self
            .store()
            .enrollment(KIND, &key, now())
            .await
            .map_err(|_| self.loan_store_error())?
            .filter(|row| !row.consumed)
        else {
            return Ok(None);
        };
        let loan = self.decode_loan(&key, &row)?;
        if loan.pending
            || !loan.incoming(user)
            || !self.eligible_login(user, loan.workspace.as_deref()).await?
        {
            return Ok(None);
        }
        Ok(self
            .source(&loan, listing)
            .await?
            .map(|source| (loan, row, source)))
    }

    async fn linked_login(
        &self,
        loan: &Loan,
        source: &StoredAccount,
    ) -> Result<Option<StoredAccount>, HttpError> {
        let (Some(user), Some(link)) = (&loan.summary.to_user_id, &loan.linked) else {
            return Ok(None);
        };
        let Some((id, _)) = link.split_once('.') else {
            return Ok(None);
        };
        Ok(self
            .store()
            .account(user, id)
            .await
            .map_err(|_| self.loan_store_error())?
            .filter(|row| loan.compatible(row, source) && selection(row) == *link))
    }

    pub(in crate::server) async fn link_loan(
        &self,
        user: &str,
        machine: &str,
        id: &str,
        choice: &str,
        browser: Option<(&HeaderMap, &enrollment::Browser)>,
    ) -> Result<(), HttpError> {
        let changed = || self.error(StatusCode::CONFLICT, "loan_login_changed");
        let (mut loan, row, source) = self
            .incoming_loan(user, id, false)
            .await?
            .ok_or_else(|| self.error(StatusCode::NOT_FOUND, "loan_not_found"))?;
        if loan.linked.is_some() {
            return Err(changed());
        }
        loan.linked = Some(choice.to_owned());
        let login = self
            .linked_login(&loan, &source)
            .await?
            .ok_or_else(changed)?;
        if !self
            .engine
            .account_summary(login)
            .map_err(|_| self.loan_store_error())?
            .available
        {
            return Err(changed());
        }
        let actor = if let Some((headers, b)) = browser {
            if b.user != user {
                return Err(changed());
            }
            self.check_loan_session(headers, b).await?;
            Some(format!("dashboard:{}", b.email))
        } else {
            None
        };
        let sealed = self.seal(&loan).map_err(|_| self.loan_store_error())?;
        let (line, audit) =
            self.loan_audit("loan_link", machine, &loan.summary, actor.as_deref())?;
        if !self
            .store()
            .link_loan(&loan.key, &row.sealed, &sealed, now(), &audit)
            .await
            .map_err(|e| self.engine_error(&e, "loan_store_unavailable"))?
        {
            return Err(changed());
        }
        eprintln!("{}", json!({"audit": line}));
        Ok(())
    }

    pub(super) async fn account_caller(
        &self,
        headers: &HeaderMap,
        requested: Option<&str>,
    ) -> Result<Caller, HttpError> {
        let token = self.bearer(headers)?;
        let denied = || self.error(StatusCode::UNAUTHORIZED, "loan_inactive");
        if token.starts_with(PREFIX) {
            let key = vault::digest(token.as_bytes());
            let row = self
                .store()
                .enrollment(KIND, &key, now())
                .await
                .map_err(|_| self.loan_store_error())?
                .filter(|r| !r.consumed)
                .ok_or_else(denied)?;
            let loan = self.decode_loan(&key, &row)?;
            if loan.pending || loan.summary.to_user_id.is_some() {
                return Err(denied());
            }
            if requested.is_some_and(|id| id != loan.summary.account_id) {
                return Err(self.error(StatusCode::FORBIDDEN, "loan_account_only"));
            }
            let account = self.source(&loan, false).await?.ok_or_else(denied)?;
            return Ok(Caller {
                id: format!("loan-{}", loan.summary.id),
                user: loan.user,
                account: Some(account),
                linked: false,
            });
        }
        if let Some(id) = requested.and_then(borrowed_id) {
            let machine = self.enrolled(headers).await?;
            let (loan, _, source) = self
                .incoming_loan(&machine.user, id, false)
                .await?
                .ok_or_else(denied)?;
            let login = self
                .linked_login(&loan, &source)
                .await?
                .ok_or_else(denied)?;
            return Ok(Caller {
                id: machine.id,
                user: machine.user,
                account: Some(login),
                linked: true,
            });
        }
        let machine = self.authorize(headers).await?;
        Ok(Caller {
            id: machine.id,
            user: machine.user,
            account: None,
            linked: false,
        })
    }

    /// A read-only directory. No machine keys, account identifiers, usage or
    /// actionable loan summaries cross this boundary into the workspace view.
    pub(in crate::server) async fn workspace_loans(
        &self,
        viewer: &enrollment::Browser,
    ) -> Option<Result<Vec<store::WorkspaceLoan>, HttpError>> {
        let workspace = self.workspace_member(&viewer.email, viewer.workspace.as_deref())?;
        Some(self.visible_loans(workspace).await)
    }

    async fn visible_loans(
        &self,
        workspace: store::WorkspaceScope<'_>,
    ) -> Result<Vec<store::WorkspaceLoan>, HttpError> {
        let rows = self
            .store()
            .workspace_loan_rows(workspace, now())
            .await
            .map_err(|_| self.loan_store_error())?;
        let mut sources = Vec::with_capacity(rows.len());
        for (key, row) in rows {
            let loan = self.decode_loan(&key, &row)?;
            if loan.pending {
                continue;
            }
            sources.push(store::LoanSource {
                key,
                workspace: loan.workspace,
                owner: loan.user,
                borrower: loan.summary.to_user_id,
                account: loan.summary.account_id,
                incarnation: loan.incarnation,
                machine: loan.summary.issued_by,
                issuer_hash: loan.issuer_hash,
            });
        }
        if sources.is_empty() {
            return Ok(vec![]);
        }
        let details = self
            .store()
            .workspace_loan_details(&sources, workspace, now())
            .await
            .map_err(|_| self.loan_store_error())?;
        let mut loans = Vec::with_capacity(details.len());
        for (index, loan) in details {
            let source = sources.get(index).ok_or_else(|| self.loan_store_error())?;
            // The store rechecked both users' issuer and domain in the same
            // snapshot as the issuer and account. Explicit grants also need
            // both addresses to remain on the allow list.
            let visible = self.loan_workspace(&loan.lender).is_some()
                && match (&source.borrower, &loan.borrower) {
                    (None, None) => true,
                    (Some(_), Some(email)) => {
                        self.loan_workspace(email).is_some()
                            && match &source.workspace {
                                Some(scope) => scope.eq_ignore_ascii_case(workspace.domain),
                                None => self.allowed(&loan.lender) && self.allowed(email),
                            }
                    }
                    _ => false,
                };
            if visible {
                loans.push(loan);
            }
        }
        loans.sort_by(|a, b| {
            a.expires_at
                .unwrap_or(i64::MAX)
                .cmp(&b.expires_at.unwrap_or(i64::MAX))
                .then(a.lender.cmp(&b.lender))
                .then(a.alias.cmp(&b.alias))
                .then(a.borrower.cmp(&b.borrower))
        });
        Ok(loans)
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
        let mut logins = None;
        let mut conflicts = std::collections::BTreeSet::new();
        for loan in grants {
            let source = self.source(&loan, true).await?;
            if let Some(recipient) = &loan.summary.to_user_id {
                let scope = loan.workspace.as_deref();
                // A policy change suspends a grant. Participants still need
                // its ID to end it, without projecting an account or choices.
                if !self.eligible_login(recipient, scope).await?
                    || (source.is_none() && !self.eligible_login(&loan.user, scope).await?)
                {
                    if !incoming_only {
                        summaries.push(loan.participant_summary(user, Login::Unavailable));
                    }
                    continue;
                }
            }
            let Some(source) = source else { continue };
            if !loan.incoming(user) {
                summaries.push(loan.summary);
                continue;
            }
            let linked = self.linked_login(&loan, &source).await?;
            let login = if let Some(row) = linked {
                let alias = row.alias.clone();
                // Do not silently choose between different logins assigned to
                // the same alias, even if the approvals were linked concurrently.
                let name = loan
                    .summary
                    .borrowed_as
                    .as_ref()
                    .ok_or_else(|| self.loan_store_error())?;
                let key = name.to_ascii_lowercase();
                let selected = accounts.entry(key.clone()).or_insert_with(|| Borrowed {
                    row: row.clone(),
                    alias: name.clone(),
                    id: loan.summary.id.clone(),
                });
                if selected.row.id != row.id || selected.row.incarnation != row.incarnation {
                    conflicts.insert(key);
                }
                Login::Linked { alias }
            } else if incoming_only {
                continue;
            } else if loan.linked.is_some() || loan.key != recipient_key(user, &loan.summary.id) {
                // Old named grants and removed logins can be returned but not reused.
                Login::Unavailable
            } else {
                if logins.is_none() {
                    logins = Some(
                        self.store()
                            .accounts(user)
                            .await
                            .map_err(|_| self.loan_store_error())?,
                    );
                }
                let mut choices = Vec::new();
                for row in logins.as_deref().unwrap_or_default() {
                    if loan.compatible(row, &source)
                        && self
                            .engine
                            .account_summary(row.clone())
                            .is_ok_and(|a| a.available)
                    {
                        choices.push(LoginChoice {
                            alias: row.alias.clone(),
                            selection: selection(row),
                        });
                    }
                }
                Login::Choose { choices }
            };
            summaries.push(loan.participant_summary(user, login));
        }
        if !conflicts.is_empty() {
            accounts.retain(|name, _| !conflicts.contains(name));
            for summary in &mut summaries {
                if summary
                    .borrowed_as
                    .as_ref()
                    .is_some_and(|name| conflicts.contains(&name.to_ascii_lowercase()))
                    && let Some(Login::Linked { alias }) = &summary.login
                {
                    summary.login = Some(Login::Conflict {
                        alias: alias.clone(),
                    });
                }
            }
        }
        let mut borrowed: Vec<_> = accounts.into_values().collect();
        borrowed.sort_by(|a, b| a.alias.cmp(&b.alias));
        summaries.sort_by_key(|loan| loan.expires_at.unwrap_or(i64::MAX));
        Ok(LoanListing {
            summaries,
            borrowed,
        })
    }

    fn loan_audit(
        &self,
        operation: &'static str,
        machine: &str,
        loan: &Summary,
        actor: Option<&str>,
    ) -> Result<(Value, Vec<u8>), HttpError> {
        let line = audit::line(&audit::Event {
            operation,
            machine,
            account: &loan.account_id,
            result: "ok",
            target: Some(&loan.id),
            rotated: None,
            reason: None,
            actor,
        })
        .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "audit_unavailable"))?;
        let sealed = self
            .seal(&line)
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "audit_unavailable"))?;
        Ok((line, sealed))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lend {
    account_id: String,
    identity: engine::Identity,
    duration_seconds: Option<u64>,
    to: Option<String>,
    #[serde(default)]
    own_login: Option<bool>,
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
    if input
        .own_login
        .is_some_and(|required| !required || input.to.is_none())
    {
        return Err(server.error(StatusCode::BAD_REQUEST, "invalid_loan_destination"));
    }
    let recipient = match input.to {
        Some(to) => Some(server.loan_recipient(&to, &owner.user).await?),
        None => None,
    };
    let (summary, token) = server
        .issue_loan(
            &owner,
            account,
            recipient,
            input.duration_seconds,
            None,
            None,
        )
        .await?;
    let mut reply = json!({"loan":summary});
    if let Some(token) = token {
        reply["token"] = json!(token);
    }
    Ok(private(reply))
}

impl Server {
    pub(in crate::server) async fn check_loan_session(
        &self,
        headers: &HeaderMap,
        browser: &enrollment::Browser,
    ) -> Result<(), HttpError> {
        enrollment::browser_session(self, headers)
            .await?
            .filter(|current| {
                current.user == browser.user
                    && current.csrf == browser.csrf
                    && current.workspace == browser.workspace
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
        approval: Option<store::OfferChange<'_>>,
    ) -> Result<(Summary, Option<String>), HttpError> {
        if account.user != owner.user || browser.is_some_and(|(_, b)| b.user != owner.user) {
            return Err(self.error(StatusCode::NOT_FOUND, "account_not_found"));
        }
        if let Some(change) = &approval
            && (browser.is_none()
                || change.account != account.id
                || change.incarnation != account.incarnation
                || change.owner != owner.user
                || !recipient
                    .as_ref()
                    .is_some_and(|u| u.id == change.member && u.email == change.member_email))
        {
            return Err(self.error(StatusCode::CONFLICT, "offer_changed"));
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
            login: None,
        };
        let (key, token, workspace) = if let Some(recipient) = recipient {
            let lender = self.loan_user(&owner.user).await?;
            let scope = self.loan_scope(&lender, &recipient)?;
            summary.borrowed_as = Some(self.borrowed_name(&lender, &summary.alias).await?);
            summary.from = Some(lender.email);
            summary.to = Some(recipient.email);
            let key = recipient_key(&recipient.id, &summary.id);
            summary.to_user_id = Some(recipient.id);
            (key, None, scope)
        } else {
            let token = format!("{PREFIX}{}", vault::secret());
            (vault::digest(token.as_bytes()), Some(token), None)
        };
        let loan = Loan {
            summary,
            user: owner.user.clone(),
            issuer_hash: owner.token_hash.clone(),
            incarnation: account.incarnation,
            key: key.clone(),
            pending: false,
            linked: None,
            workspace,
        };
        let row = EnrollmentRow {
            lookup: Some(owner.user.clone()),
            sealed: self.seal(&loan).map_err(|_| self.loan_store_error())?,
            expires_at: loan.expires_at(),
            consumed: false,
        };
        let actor = browser.map(|(_, b)| format!("dashboard:{}", b.email));
        let (line, audit) =
            self.loan_audit("loan_create", &owner.id, &loan.summary, actor.as_deref())?;
        self.source(&loan, false)
            .await?
            .ok_or_else(|| self.error(StatusCode::CONFLICT, "loan_account_changed"))?;
        if let Some((headers, b)) = browser {
            self.check_loan_session(headers, b).await?;
        }
        if !self
            .store()
            .publish_loan(&key, &row, &audit, approval.map(|change| (owner, change)))
            .await
            .map_err(|e| self.engine_error(&e, "loan_store_unavailable"))?
        {
            return Err(self.error(StatusCode::CONFLICT, "offer_changed"));
        }
        eprintln!("{}", json!({"audit": line}));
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
        let (line, audit) =
            self.loan_audit("loan_end", machine, &loan.summary, actor.as_deref())?;
        match self
            .store()
            .end_loan(&loan.key, now(), &audit)
            .await
            .map_err(|e| self.engine_error(&e, "loan_store_unavailable"))?
        {
            LoanEnd::Inactive => return Err(missing()),
            LoanEnd::Recorded => {}
            LoanEnd::Recovered => {
                self.record_failure(StatusCode::SERVICE_UNAVAILABLE, "audit_unavailable")
            }
        }
        eprintln!("{}", json!({"audit": line}));
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Link {
    id: String,
    selection: String,
}

pub(super) async fn link(
    State(server): Shared,
    headers: HeaderMap,
    input: Body<Link>,
) -> Result<Response, HttpError> {
    let machine = server.enrolled(&headers).await?;
    let input = body(&server, input)?;
    server
        .link_loan(
            &machine.user,
            &machine.id,
            &input.id,
            &input.selection,
            None,
        )
        .await?;
    Ok(private(json!({"id":input.id})))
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

//! One process, one sealed file. A change is applied to a copy and published with one
//! atomic write, so a stop leaves either the old or the new state, never a mix.
use super::*;
use crate::server::{fs, vault};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Clone, Default, Serialize, Deserialize)]
struct Tables {
    /// Live accounts by ID.
    accounts: BTreeMap<String, StoredAccount>,
    /// Deleted incarnations, grant erased, kept as markers like the PostgreSQL rows.
    retired: Vec<StoredAccount>,
    /// account ID -> (holder, epoch, expires_at in ms)
    leases: BTreeMap<String, (String, i64, i64)>,
    /// Append-only: (user, account ID, alias, deleted_at).
    deletions: Vec<(String, String, String, i64)>,
    /// "user\u{1f}admission ID" -> marker
    admissions: BTreeMap<String, Marker>,
    /// "user\u{1f}admission ID" -> row
    pending: BTreeMap<String, PendingRow>,
    flows: BTreeMap<String, FlowRow>,
    usage: BTreeMap<String, Vec<u8>>,
    audit: Vec<Vec<u8>>,
    /// Scoped account-reset audit request hashes already appended.
    #[serde(default)]
    audit_reset_keys: BTreeSet<String>,
    users: Vec<User>,
    machines: Vec<Machine>,
    /// "kind\u{1f}key" -> row
    enrollment: BTreeMap<String, EnrollmentRow>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Marker {
    account: String,
    incarnation: String,
    kind: AdmissionKind,
    /// Revoked by a delete of its account.
    revoked: bool,
}

pub struct FileStore {
    path: PathBuf,
    key: PathBuf,
    tables: Mutex<Tables>,
    _owner: vault::Lock,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
fn slot(a: &str, b: &str) -> String {
    format!("{a}\u{1f}{b}")
}

fn workspace_user(user: &User, domain: &str) -> bool {
    user.enabled
        && user
            .workspace
            .as_deref()
            .is_some_and(|d| d.eq_ignore_ascii_case(domain))
        && user
            .email
            .split_once('@')
            .is_some_and(|(_, d)| d.eq_ignore_ascii_case(domain))
}

impl FileStore {
    /// Create an empty store. Fails when one exists.
    pub fn create(state: &Path, key: &Path) -> Result<()> {
        fs::ensure_private_dir(state)?;
        let _owner = vault::lock(state, "owner.lock")?;
        let path = state.join("state.enc");
        if path.try_exists()? {
            anyhow::bail!("server state already initialized");
        }
        vault::seal(&path, key, &Tables::default())
    }
    pub fn exists(state: &Path) -> Result<bool> {
        Ok(state.join("state.enc").try_exists()?)
    }
    /// Open the store and take the process lock: one process per state directory.
    pub fn open(state: &Path, key: &Path) -> Result<Self> {
        let owner = vault::lock(state, "owner.lock")?;
        let path = state.join("state.enc");
        let tables = vault::unseal(&path, key)?;
        Ok(Self {
            path,
            key: key.into(),
            tables: Mutex::new(tables),
            _owner: owner,
        })
    }
    pub fn holder(&self) -> &str {
        "local"
    }
    fn read<T>(&self, f: impl FnOnce(&Tables) -> T) -> T {
        f(&self.tables.lock().expect("store lock"))
    }
    /// Check and change under one lock. `f` works on a copy and returns its result and
    /// whether it changed anything; a change is published with one atomic write.
    fn transact<T>(&self, f: impl FnOnce(&mut Tables) -> (T, bool)) -> Result<T> {
        let mut tables = self.tables.lock().expect("store lock");
        let mut next = tables.clone();
        let (result, changed) = f(&mut next);
        if changed {
            vault::seal(&self.path, &self.key, &next)?;
            *tables = next;
        }
        Ok(result)
    }
    fn write(&self, f: impl FnOnce(&mut Tables)) -> Result<()> {
        self.transact(|t| (f(t), true))
    }
    pub fn ready(&self) -> Result<()> {
        Ok(())
    }
    pub fn account(&self, user: &str, id: &str) -> Result<Option<StoredAccount>> {
        Ok(self.read(|t| t.accounts.get(id).filter(|a| a.user == user).cloned()))
    }
    pub fn accounts(&self, user: &str) -> Result<Vec<StoredAccount>> {
        Ok(self.read(|t| {
            t.accounts
                .values()
                .filter(|a| a.user == user)
                .cloned()
                .collect()
        }))
    }
    fn fenced(t: &Tables, id: &str, fence: Fence<'_>) -> bool {
        let (lease, live) = match fence {
            Fence::Live(lease) => (lease, true),
            Fence::Held(lease) => (lease, false),
        };
        t.leases.get(id).is_some_and(|(holder, epoch, expires)| {
            *holder == lease.holder && *epoch == lease.epoch && (!live || *expires > now())
        })
    }
    pub fn put_account(
        &self,
        account: &StoredAccount,
        expected: i64,
        fence: Fence<'_>,
    ) -> Result<bool> {
        self.transact(|t| {
            let id = &account.id;
            let allowed = t.accounts.get(id).is_some_and(|a| {
                a.revision == expected
                    && a.user == account.user
                    && a.incarnation == account.incarnation
            }) && Self::fenced(t, id, fence);
            if allowed {
                t.accounts.insert(id.clone(), account.clone());
            }
            (allowed, allowed)
        })
    }
    pub fn admit(&self, admission: &Admission) -> Result<AdmitOutcome> {
        let a = &admission.account;
        let pending_key = slot(&a.user, &admission.admission_id);
        self.transact(|t| {
            let live = t
                .pending
                .get(&pending_key)
                .is_some_and(|p| p.state == PendingState::Live);
            let flow_live = admission.login_id.as_ref().is_none_or(|login| {
                t.flows
                    .get(login)
                    .is_some_and(|f| f.user == a.user && !f.cancelled && !f.consumed)
            });
            if !live || !flow_live {
                return (AdmitOutcome::Cancelled, false);
            }
            // A renewal writes over the live incarnation it read; a new account is new.
            let same = match t.accounts.get(&a.id) {
                Some(c) => {
                    Some(c.revision) == admission.expected_revision
                        && c.incarnation == a.incarnation
                        && c.user == a.user
                }
                None => admission.expected_revision.is_none(),
            };
            let identity_taken = t.accounts.values().any(|o| {
                o.id != a.id
                    && o.account_uuid == a.account_uuid
                    && o.organization_uuid == a.organization_uuid
            });
            let alias_taken = t.accounts.values().any(|o| {
                o.id != a.id && o.user == a.user && o.alias.eq_ignore_ascii_case(&a.alias)
            });
            if !same || alias_taken {
                return (AdmitOutcome::Conflict, false);
            }
            if identity_taken {
                return (AdmitOutcome::IdentityTaken, false);
            }
            t.accounts.insert(a.id.clone(), a.clone());
            t.admissions.insert(
                pending_key.clone(),
                Marker {
                    account: a.id.clone(),
                    incarnation: a.incarnation.clone(),
                    kind: admission.kind,
                    revoked: false,
                },
            );
            if let Some(p) = t.pending.get_mut(&pending_key) {
                p.state = PendingState::Committed;
                p.sealed.clear();
            }
            if let Some(login) = &admission.login_id
                && let Some(f) = t.flows.get_mut(login)
            {
                f.consumed = true;
                f.retained = None;
            }
            (AdmitOutcome::Committed, true)
        })
    }
    pub fn admission(&self, user: &str, admission_id: &str) -> Result<Option<Admitted>> {
        Ok(self.read(|t| {
            let m = t.admissions.get(&slot(user, admission_id))?;
            let live = t
                .accounts
                .get(&m.account)
                .filter(|a| !m.revoked && a.user == user && a.incarnation == m.incarnation);
            Some(match live {
                Some(account) => Admitted::Live {
                    kind: m.kind,
                    account: account.clone(),
                },
                None => Admitted::Gone,
            })
        }))
    }
    pub fn delete(&self, user: &str, id: &str) -> Result<bool> {
        self.transact(|t| {
            if t.accounts.get(id).is_none_or(|a| a.user != user) {
                return (false, false);
            }
            // Keep the row as a marker; erase the grant.
            let mut row = t.accounts.remove(id).expect("checked above");
            row.sealed.clear();
            row.revision += 1;
            let alias = row.alias.clone();
            t.retired.push(row);
            // A new epoch fences every write of a refresh that was in flight.
            if let Some((holder, epoch, expires)) = t.leases.get_mut(id) {
                *holder = "deleted".into();
                *epoch += 1;
                *expires = now();
            }
            t.usage.remove(id);
            t.deletions
                .push((user.into(), id.into(), alias.clone(), now()));
            let prefix = slot(user, "");
            for (key, m) in t.admissions.iter_mut() {
                if key.starts_with(&prefix) && m.account == id {
                    m.revoked = true;
                }
            }
            for p in t.pending.values_mut() {
                if p.user == user
                    && p.alias.eq_ignore_ascii_case(&alias)
                    && p.state == PendingState::Live
                {
                    p.state = PendingState::Cancelled;
                    p.sealed.clear();
                }
            }
            for f in t.flows.values_mut() {
                if f.user == user && f.alias.eq_ignore_ascii_case(&alias) && !f.consumed {
                    f.cancelled = true;
                    f.retained = None;
                }
            }
            (true, true)
        })
    }
    pub fn deleted(&self, user: &str, id: &str) -> Result<bool> {
        Ok(self.read(|t| {
            !t.accounts.contains_key(id)
                && t.deletions.iter().any(|(u, i, _, _)| u == user && i == id)
        }))
    }
    #[cfg(test)]
    pub fn account_rows(&self, id: &str) -> Result<Vec<(String, bool)>> {
        Ok(self.read(|t| {
            let retired = t.retired.iter().filter(|a| a.id == id);
            retired
                .map(|a| (a.incarnation.clone(), true))
                .chain(t.accounts.get(id).map(|a| (a.incarnation.clone(), false)))
                .collect()
        }))
    }
    pub fn acquire_lease(&self, id: &str, ttl_ms: i64) -> Result<Option<Lease>> {
        let holder = self.holder().to_owned();
        self.transact(|t| {
            let now = now();
            let free = t
                .leases
                .get(id)
                .is_none_or(|(h, _, expires)| *expires <= now || *h == holder);
            if !free {
                return (None, false);
            }
            let epoch = t.leases.get(id).map_or(1, |(_, e, _)| e + 1);
            t.leases
                .insert(id.into(), (holder.clone(), epoch, now + ttl_ms));
            let lease = Lease {
                holder,
                epoch,
                remaining_ms: ttl_ms,
                taken: std::time::Instant::now(),
            };
            (Some(lease), true)
        })
    }
    pub fn renew_lease(&self, lease: &Lease, id: &str, ttl_ms: i64) -> Result<Option<Lease>> {
        self.transact(|t| {
            let now = now();
            let live = t.leases.get(id).is_some_and(|(h, e, expires)| {
                *h == lease.holder && *e == lease.epoch && *expires > now
            });
            if !live {
                return (None, false);
            }
            t.leases
                .insert(id.into(), (lease.holder.clone(), lease.epoch, now + ttl_ms));
            let renewed = Lease {
                remaining_ms: ttl_ms,
                taken: std::time::Instant::now(),
                ..lease.clone()
            };
            (Some(renewed), true)
        })
    }
    pub fn release_lease(&self, lease: &Lease, id: &str) -> Result<()> {
        self.transact(|t| match t.leases.get_mut(id) {
            Some(entry) if entry.0 == lease.holder && entry.1 == lease.epoch => {
                entry.2 = now();
                ((), true)
            }
            _ => ((), false),
        })
    }
    pub fn pending(&self, user: &str, admission_id: &str) -> Result<Option<PendingRow>> {
        Ok(self.read(|t| t.pending.get(&slot(user, admission_id)).cloned()))
    }
    pub fn cancel_admission(
        &self,
        user: &str,
        admission_id: &str,
        alias: &str,
    ) -> Result<CancelOutcome> {
        let key = slot(user, admission_id);
        self.transact(|t| {
            if t.admissions.contains_key(&key) {
                return (CancelOutcome::Admitted, false);
            }
            // Cancel a kept grant (erasing it), or leave a tombstone that put_pending never
            // replaces, so a delayed import finds a cancelled row.
            let row = t.pending.entry(key).or_insert_with(|| PendingRow {
                user: user.into(),
                alias: alias.into(),
                state: PendingState::Cancelled,
                sealed: Vec::new(),
            });
            if row.state != PendingState::Committed {
                row.state = PendingState::Cancelled;
                row.sealed.clear();
            }
            (CancelOutcome::Cancelled, true)
        })
    }
    pub fn put_pending(
        &self,
        admission_id: &str,
        row: &PendingRow,
        login_id: Option<&str>,
    ) -> Result<()> {
        let key = slot(&row.user, admission_id);
        self.transact(|t| {
            let flow_live = login_id.is_none_or(|login| {
                t.flows
                    .get(login)
                    .is_some_and(|f| f.user == row.user && !f.cancelled && !f.consumed)
            });
            if t.pending.contains_key(&key) || !flow_live {
                return ((), false);
            }
            t.pending.insert(key, row.clone());
            ((), true)
        })
    }
    pub fn flow(&self, user: &str, id: &str) -> Result<Option<FlowRow>> {
        Ok(self.read(|t| t.flows.get(id).filter(|f| f.user == user).cloned()))
    }
    pub fn put_flow(&self, id: &str, row: &FlowRow, target: FlowTarget<'_>) -> Result<bool> {
        self.transact(|t| {
            let holds = match target {
                FlowTarget::New => !t
                    .accounts
                    .values()
                    .any(|a| a.user == row.user && a.alias.eq_ignore_ascii_case(&row.alias)),
                FlowTarget::Renew {
                    account,
                    incarnation,
                } => t.accounts.get(account).is_some_and(|a| {
                    a.user == row.user
                        && a.incarnation == incarnation
                        && a.alias.eq_ignore_ascii_case(&row.alias)
                }),
            };
            if holds {
                t.flows.insert(id.into(), row.clone());
            }
            (holds, holds)
        })
    }
    pub fn start_exchange(&self, user: &str, id: &str) -> Result<bool> {
        self.transact(|t| match t.flows.get_mut(id) {
            Some(f) if f.user == user && !f.exchanging && !f.cancelled && !f.consumed => {
                f.exchanging = true;
                (true, true)
            }
            _ => (false, false),
        })
    }
    pub fn retain(&self, user: &str, id: &str, sealed: &[u8]) -> Result<bool> {
        self.transact(|t| match t.flows.get_mut(id) {
            Some(f) if f.user == user && !f.cancelled && !f.consumed => {
                f.retained = Some(sealed.to_vec());
                (true, true)
            }
            _ => (false, false),
        })
    }
    pub fn usage(&self, id: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.read(|t| t.usage.get(id).cloned()))
    }
    pub fn user_usage(&self, user: &str) -> Result<Vec<(String, Vec<u8>)>> {
        Ok(self.read(|t| {
            t.accounts
                .values()
                .filter(|a| a.user == user)
                .filter_map(|a| Some((a.id.clone(), t.usage.get(&a.id)?.clone())))
                .filter(|(_, sealed)| !sealed.is_empty())
                .collect()
        }))
    }
    pub fn put_usage(&self, id: &str, sealed: &[u8]) -> Result<()> {
        self.transact(|t| {
            let keep = t.accounts.contains_key(id) || id.starts_with("__");
            if keep {
                t.usage.insert(id.into(), sealed.to_vec());
            }
            ((), keep)
        })
    }
    pub fn append_audit(&self, sealed: &[u8]) -> Result<()> {
        self.write(|t| t.audit.push(sealed.to_vec()))
    }
    pub fn append_audit_idempotent(
        &self,
        sealed: &[u8],
        user: &str,
        organization: &str,
        account: &str,
        request_id: &str,
    ) -> Result<bool> {
        let request_hash = crate::server::vault::digest(request_id.as_bytes());
        let key = format!("{user}\u{1f}{organization}\u{1f}{account}\u{1f}{request_hash}");
        self.transact(|t| {
            if !t.audit_reset_keys.insert(key) {
                return (false, false);
            }
            t.audit.push(sealed.to_vec());
            (true, true)
        })
    }
    pub fn audit(&self) -> Result<Vec<Vec<u8>>> {
        Ok(self.read(|t| t.audit.clone()))
    }
    pub fn users(&self) -> Result<Vec<User>> {
        Ok(self.read(|t| t.users.clone()))
    }
    pub fn user(&self, id: &str) -> Result<Option<User>> {
        Ok(self.read(|t| t.users.iter().find(|u| u.id == id).cloned()))
    }
    pub(super) fn enabled_emails(
        &self,
        ids: &[&str],
        domain: &str,
    ) -> Result<BTreeMap<String, String>> {
        let ids: BTreeSet<_> = ids.iter().copied().collect();
        Ok(self.read(|t| {
            t.users
                .iter()
                .filter(|u| workspace_user(u, domain) && ids.contains(u.id.as_str()))
                .map(|u| (u.id.clone(), u.email.clone()))
                .collect()
        }))
    }
    pub fn users_by_email(&self, email: &str) -> Result<Vec<User>> {
        Ok(self.read(|t| {
            t.users
                .iter()
                .filter(|u| u.email.eq_ignore_ascii_case(email))
                .cloned()
                .collect()
        }))
    }
    pub fn record_user(&self, id: &str, email: &str, workspace: Option<&str>) -> Result<bool> {
        self.transact(|t| {
            if let Some(user) = t.users.iter_mut().find(|u| u.id == id) {
                if !user.enabled {
                    return (false, false);
                }
                user.email = email.into();
                user.workspace = workspace.map(str::to_owned);
            } else {
                t.users.push(User {
                    id: id.into(),
                    email: email.into(),
                    enabled: true,
                    workspace: workspace.map(str::to_owned),
                });
            }
            (true, true)
        })
    }
    pub fn set_user_enabled(&self, email: &str, enabled: bool) -> Result<bool> {
        self.transact(|t| {
            let mut found = false;
            for user in t
                .users
                .iter_mut()
                .filter(|u| u.email.eq_ignore_ascii_case(email))
            {
                user.enabled = enabled;
                found = true;
            }
            (found, found)
        })
    }
    pub fn machines(&self, user: &str) -> Result<Vec<MachineSummary>> {
        Ok(self.read(|t| {
            let mut machines: Vec<MachineSummary> = t
                .machines
                .iter()
                .filter(|m| m.user == user)
                .map(|m| MachineSummary {
                    id: m.id.clone(),
                    revoked: m.revoked,
                    last_seen_at: m.last_seen_at,
                })
                .collect();
            machines.sort_by(|a, b| a.id.cmp(&b.id));
            machines
        }))
    }
    /// Writes the whole sealed state, at most once per machine per `SEEN_EVERY_MS`.
    pub fn seen_machine(&self, id: &str, now: i64) -> Result<bool> {
        self.transact(|t| {
            let mut wrote = false;
            for m in t.machines.iter_mut().filter(|m| {
                m.id == id
                    && !m.revoked
                    && m.last_seen_at
                        .is_none_or(|at| at < now - super::SEEN_EVERY_MS)
            }) {
                m.last_seen_at = Some(now);
                wrote = true;
            }
            (wrote, wrote)
        })
    }
    pub(super) fn loan_issuer(&self, user: &str, id: &str) -> Result<Option<Machine>> {
        Ok(self.read(|t| {
            t.machines
                .iter()
                .find(|m| m.user == user && m.id == id && !m.revoked)
                .cloned()
        }))
    }
    pub fn machine_by_token(&self, token_hash: &str) -> Result<Option<Machine>> {
        Ok(self.read(|t| {
            t.machines
                .iter()
                .find(|m| m.token_hash == token_hash)
                .cloned()
        }))
    }
    pub fn add_machine(&self, machine: &Machine) -> Result<()> {
        self.write(|t| t.machines.push(machine.clone()))
    }
    pub fn replace_machine(&self, machine: &Machine) -> Result<bool> {
        self.transact(|t| {
            if !t
                .users
                .iter()
                .any(|user| user.id == machine.user && user.enabled)
            {
                return (false, false);
            }
            t.machines.retain(|prior| prior.id != machine.id);
            t.machines.push(machine.clone());
            (true, true)
        })
    }
    pub fn revoke_machine(&self, id: &str, user: Option<&str>) -> Result<bool> {
        self.transact(|t| {
            let mut found = false;
            for m in t
                .machines
                .iter_mut()
                .filter(|m| m.id == id && user.is_none_or(|u| m.user == u))
            {
                m.revoked = true;
                found = true;
            }
            (found, found)
        })
    }
    pub fn revoke_active_machine(&self, id: &str, user: &str) -> Result<bool> {
        self.transact(|t| {
            let mut changed = false;
            for m in t
                .machines
                .iter_mut()
                .filter(|m| m.id == id && m.user == user && !m.revoked)
            {
                m.revoked = true;
                changed = true;
            }
            (changed, changed)
        })
    }
    pub fn put_enrollment(&self, kind: &str, key: &str, row: &EnrollmentRow) -> Result<()> {
        self.write(|t| {
            t.enrollment.insert(slot(kind, key), row.clone());
        })
    }
    pub(super) fn publish_loan(
        &self,
        key: &str,
        row: &EnrollmentRow,
        audit: &[u8],
        approval: Option<(&Machine, OfferChange<'_>)>,
    ) -> Result<bool> {
        self.transact(|t| {
            let slot = slot(PERSONAL_LOAN, key);
            if t.enrollment.contains_key(&slot) {
                return (Err(anyhow::anyhow!("duplicate loan")), false);
            }
            if let Some((issuer, change)) = approval {
                let active = t.machines.iter().any(|m| {
                    m.id == issuer.id
                        && m.user == change.owner
                        && m.token_hash == issuer.token_hash
                        && !m.revoked
                });
                if !active || !Self::apply_offer(t, change) {
                    return (Ok(false), false);
                }
            }
            t.enrollment.insert(slot, row.clone());
            t.audit.push(audit.to_vec());
            (Ok(true), true)
        })?
    }
    pub(super) fn link_loan(
        &self,
        key: &str,
        expected: &[u8],
        sealed: &[u8],
        now: i64,
        audit: &[u8],
    ) -> Result<bool> {
        self.transact(|t| match t.enrollment.get_mut(&slot(PERSONAL_LOAN, key)) {
            Some(row) if !row.consumed && row.expires_at > now && row.sealed == expected => {
                row.sealed = sealed.to_vec();
                t.audit.push(audit.to_vec());
                (true, true)
            }
            _ => (false, false),
        })
    }
    pub(super) fn end_loan(&self, key: &str, now: i64, audit: &[u8]) -> Result<LoanEnd> {
        self.transact(|t| match t.enrollment.get_mut(&slot(PERSONAL_LOAN, key)) {
            Some(row) if !row.consumed && row.expires_at > now => {
                row.consumed = true;
                t.audit.push(audit.to_vec());
                (LoanEnd::Recorded, true)
            }
            _ => (LoanEnd::Inactive, false),
        })
    }
    pub(super) fn put_loan_review(&self, key: &str, row: &EnrollmentRow, now: i64) -> Result<()> {
        let prefix = slot(LOAN_REVIEW, "");
        let inserted = self.transact(|t| {
            let slot = slot(LOAN_REVIEW, key);
            if t.enrollment.contains_key(&slot) {
                return (false, false);
            }
            for (name, r) in t.enrollment.range_mut(prefix.clone()..) {
                if !name.starts_with(&prefix) {
                    break;
                }
                if r.lookup.is_none() && (r.consumed || r.expires_at <= now) {
                    r.consumed = true;
                    r.sealed.clear();
                    r.lookup = Some("retired".into());
                }
            }
            t.enrollment.insert(slot, row.clone());
            (true, true)
        })?;
        anyhow::ensure!(inserted, "duplicate loan review");
        Ok(())
    }
    pub fn find_enrollment(
        &self,
        kind: &str,
        lookup: &str,
        now: i64,
    ) -> Result<Option<(String, EnrollmentRow)>> {
        Ok(self.read(|t| {
            t.enrollment.iter().find_map(|(slot, r)| {
                let (k, key) = slot.split_once('\u{1f}')?;
                (k == kind
                    && r.lookup.as_deref() == Some(lookup)
                    && !r.consumed
                    && r.expires_at > now)
                    .then(|| (key.to_owned(), r.clone()))
            })
        }))
    }
    pub fn active_loans(
        &self,
        kind: &str,
        user: &str,
        incoming_only: bool,
        now: i64,
    ) -> Result<Vec<(String, EnrollmentRow)>> {
        let prefix = slot(kind, "");
        let recipient = format!("{user}:");
        Ok(self.read(|t| {
            t.enrollment
                .range(prefix.clone()..)
                .take_while(|(name, _)| name.starts_with(&prefix))
                .filter_map(|(name, row)| {
                    let key = name.strip_prefix(&prefix)?;
                    let involved = key.starts_with(&recipient)
                        || (!incoming_only && row.lookup.as_deref() == Some(user));
                    (involved && !row.consumed && row.expires_at > now)
                        .then(|| (key.to_owned(), row.clone()))
                })
                .collect()
        }))
    }
    pub(super) fn workspace_loan_rows(
        &self,
        domain: &str,
        now: i64,
    ) -> Result<Vec<(String, EnrollmentRow)>> {
        let prefix = slot(PERSONAL_LOAN, "");
        Ok(self.read(|t| {
            let owners: BTreeSet<_> = t
                .users
                .iter()
                .filter(|u| workspace_user(u, domain))
                .map(|u| &u.id)
                .collect();
            t.enrollment
                .range(prefix.clone()..)
                .take_while(|(name, _)| name.starts_with(&prefix))
                .filter(|(_, row)| {
                    !row.consumed
                        && row.expires_at > now
                        && row.lookup.as_ref().is_some_and(|id| owners.contains(id))
                })
                .map(|(name, row)| (name[prefix.len()..].to_owned(), row.clone()))
                .collect()
        }))
    }

    pub(super) fn workspace_loan_details(
        &self,
        sources: &[LoanSource],
        domain: &str,
        now: i64,
    ) -> Result<Vec<(usize, WorkspaceLoan)>> {
        Ok(self.read(|t| {
            let users: BTreeMap<_, _> = t
                .users
                .iter()
                .filter(|u| workspace_user(u, domain))
                .map(|u| (&u.id, &u.email))
                .collect();
            let machines: BTreeMap<_, _> = t
                .machines
                .iter()
                .filter(|m| !m.revoked)
                .map(|m| (&m.id, m))
                .collect();
            sources
                .iter()
                .enumerate()
                .filter_map(|(index, s)| {
                    let row = t.enrollment.get(&slot(PERSONAL_LOAN, &s.key))?;
                    let account = t.accounts.get(&s.account)?;
                    let machine = machines.get(&s.machine)?;
                    if row.consumed
                        || row.expires_at <= now
                        || row.lookup.as_ref() != Some(&s.owner)
                        || account.user != s.owner
                        || account.incarnation != s.incarnation
                        || machine.user != s.owner
                        || machine.token_hash != s.issuer_hash
                    {
                        return None;
                    }
                    Some((
                        index,
                        WorkspaceLoan {
                            alias: account.alias.clone(),
                            lender: users.get(&s.owner)?.to_string(),
                            borrower: match &s.borrower {
                                Some(id) => Some(users.get(id)?.to_string()),
                                None => None,
                            },
                            expires_at: (row.expires_at != i64::MAX).then_some(row.expires_at),
                        },
                    ))
                })
                .collect()
        }))
    }
    pub(super) fn offers(&self, domain: &str, offer: Option<&str>) -> Result<Vec<ListedOffer>> {
        let prefix = slot(WORKSPACE_OFFER, "");
        Ok(self.read(|t| {
            let owners: BTreeMap<_, _> = t
                .users
                .iter()
                .filter(|u| workspace_user(u, domain))
                .map(|u| (&u.id, &u.email))
                .collect();
            t.enrollment
                .range(prefix.clone()..)
                .take_while(|(name, _)| name.starts_with(&prefix))
                .filter(|(_, r)| {
                    !r.consumed && offer.is_none_or(|id| r.lookup.as_deref() == Some(id))
                })
                .filter_map(|(name, row)| {
                    let a = t.accounts.get(name.strip_prefix(&prefix)?)?;
                    Some(ListedOffer {
                        account: a.id.clone(),
                        incarnation: a.incarnation.clone(),
                        alias: a.alias.clone(),
                        owner: a.user.clone(),
                        email: owners.get(&a.user)?.to_string(),
                        requests: Vec::new(),
                        row: row.clone(),
                    })
                })
                .collect()
        }))
    }

    pub(super) fn offer_requests(
        &self,
        inboxes: &[&str],
        keys: &[String],
    ) -> Result<Vec<(String, String, Vec<u8>)>> {
        let prefix = slot(OFFER_REQUEST, "");
        let inboxes: BTreeSet<_> = inboxes.iter().copied().collect();
        let keys: BTreeSet<_> = keys.iter().map(String::as_str).collect();
        Ok(self.read(|t| {
            t.enrollment
                .range(prefix.clone()..)
                .take_while(|(name, _)| name.starts_with(&prefix))
                .filter_map(|(name, row)| {
                    let id = row.lookup.as_deref()?;
                    let key = name.strip_prefix(&prefix)?;
                    (!row.consumed && (inboxes.contains(id) || keys.contains(key)))
                        .then(|| (id.to_owned(), key.to_owned(), row.sealed.clone()))
                })
                .collect()
        }))
    }

    pub(super) fn change_offer(&self, change: OfferChange<'_>) -> Result<bool> {
        self.transact(|t| {
            let changed = Self::apply_offer(t, change);
            (changed, changed)
        })
    }

    fn apply_offer(t: &mut Tables, change: OfferChange<'_>) -> bool {
        let key = slot(WORKSPACE_OFFER, change.account);
        let enabled = |id: &str, email: &str| {
            t.users.iter().any(|u| {
                u.id == id
                    && workspace_user(u, change.domain)
                    && u.email.eq_ignore_ascii_case(email)
            })
        };
        if !enabled(change.owner, change.email)
            || !enabled(change.member, change.member_email)
            || !t
                .accounts
                .get(change.account)
                .is_some_and(|a| a.user == change.owner && a.incarnation == change.incarnation)
            || t.enrollment.get(&key) != change.prior
        {
            return false;
        }
        match change.write {
            OfferWrite::Listing(row) => {
                // Closing or replacing an obsolete incarnation retires the entire inbox.
                if let Some(prior) = change.prior.filter(|r| !r.consumed) {
                    let Some(id) = prior.lookup.as_deref() else {
                        return false;
                    };
                    let prefix = slot(OFFER_REQUEST, &request_key(id, ""));
                    for (name, request) in t.enrollment.range_mut(prefix.clone()..) {
                        if !name.starts_with(&prefix) {
                            break;
                        }
                        if !request.consumed && request.lookup == prior.lookup {
                            request.consumed = true;
                            request.sealed.clear();
                        }
                    }
                }
                t.enrollment.insert(key, row.clone());
            }
            OfferWrite::Request {
                requester,
                expected,
                row,
            } => {
                let Some(id) = row.lookup.as_deref() else {
                    return false;
                };
                if !change
                    .prior
                    .is_some_and(|p| !p.consumed && p.lookup == row.lookup)
                {
                    return false;
                }
                let key = slot(OFFER_REQUEST, &request_key(id, requester));
                let current = t.enrollment.get(&key);
                if current.is_some_and(|r| r.lookup != row.lookup)
                    || current.filter(|r| !r.consumed).map(|r| &r.sealed) != expected.as_ref()
                {
                    return false;
                }
                if expected.is_none() {
                    let prefix = slot(OFFER_REQUEST, &request_key(id, ""));
                    let count = t
                        .enrollment
                        .range(prefix.clone()..)
                        .take_while(|(name, _)| name.starts_with(&prefix))
                        .filter(|(_, r)| !r.consumed && r.lookup == row.lookup)
                        .count();
                    if count >= MAX_OFFER_REQUESTS {
                        return false;
                    }
                }
                t.enrollment.insert(key, row.clone());
            }
        }
        t.audit.push(change.audit.to_vec());
        true
    }

    pub fn enrollment(&self, kind: &str, key: &str, now: i64) -> Result<Option<EnrollmentRow>> {
        Ok(self.read(|t| {
            t.enrollment
                .get(&slot(kind, key))
                .filter(|r| r.expires_at > now)
                .cloned()
        }))
    }
    pub fn swap_enrollment(
        &self,
        kind: &str,
        key: &str,
        expected: &[u8],
        sealed: &[u8],
    ) -> Result<bool> {
        self.transact(|t| match t.enrollment.get_mut(&slot(kind, key)) {
            Some(r) if !r.consumed && r.sealed == expected => {
                r.sealed = sealed.to_vec();
                (true, true)
            }
            _ => (false, false),
        })
    }
    pub fn consume_enrollment(
        &self,
        kind: &str,
        key: &str,
        now: i64,
    ) -> Result<Option<EnrollmentRow>> {
        self.transact(|t| match t.enrollment.get_mut(&slot(kind, key)) {
            Some(r) if !r.consumed && r.expires_at > now => {
                let row = r.clone();
                r.consumed = true;
                (Some(row), true)
            }
            _ => (None, false),
        })
    }
}

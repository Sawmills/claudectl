//! HTTP contract, machine authorization, and the company-user allow list.
use super::{
    audit, dashboard,
    engine::{
        self, AccountUnverified, Endpoints, Engine, ExpiredRefreshFailed, Gone, NotFound,
        RefreshInProgress, Superseded, Unrotated,
    },
    enrollment,
    store::{self, Machine, Store},
    vault,
};
use anyhow::{Result, bail};
use axum::{
    Json, Router,
    extract::{Path as UrlPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Semaphore;

mod loans;

pub struct Sso {
    pub config: PathBuf,
    pub public_url: String,
    pub workspace: Option<Workspace>,
}

/// Explicit opt-in, independent of the exact-address list and local issuance.
pub struct Workspace {
    pub domain: String,
    pub show_loans: bool,
}

/// Where server state lives.
#[derive(Clone)]
pub enum StoreConfig {
    /// One sealed file; one process. For tests and single-machine use.
    File(PathBuf),
    /// PostgreSQL; several replicas.
    Postgres(String),
}

pub struct Config {
    pub store: StoreConfig,
    pub key: PathBuf,
    /// Individually permitted addresses, including any operator-enrolled users.
    pub allowed_users: Vec<String>,
    pub sso: Option<Sso>,
    /// Legacy launch configuration; ignored by the unauthenticated `/metrics` route.
    pub metrics_token_hash: Option<String>,
    pub endpoints: Endpoints,
}

pub struct Server {
    key: PathBuf,
    engine: Arc<Engine>,
    pub(super) sso: Option<enrollment::Sso>,
    allowed: Vec<String>,
    /// Per reason: failure count and the Unix time of the last one.
    failures: Arc<StdMutex<BTreeMap<&'static str, (u64, i64)>>>,
    seen_writes: SeenWrites,
    work: Arc<Semaphore>,
    /// Queue live usage before shared work admission; the engine serializes polls anyway.
    usage_work: Arc<Semaphore>,
    /// Set on shutdown: readiness fails while in-flight work finishes.
    draining: AtomicBool,
}

/// Machines with a last-seen write in flight: at most one per machine, so a burst of
/// requests from one machine starts one write, not one per request.
#[derive(Clone, Default)]
pub(super) struct SeenWrites(Arc<StdMutex<std::collections::HashSet<String>>>);
/// Frees the machine's slot when its write ends.
pub(super) struct SeenGuard {
    writes: SeenWrites,
    id: String,
}
impl SeenWrites {
    pub(super) fn begin(&self, id: &str) -> Option<SeenGuard> {
        let mut pending = self.0.lock().expect("seen writes lock");
        if !pending.insert(id.to_owned()) {
            return None;
        }
        Some(SeenGuard {
            writes: self.clone(),
            id: id.to_owned(),
        })
    }
}
impl Drop for SeenGuard {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.writes.0.lock() {
            pending.remove(&self.id);
        }
    }
}

pub struct HttpError {
    pub(super) status: StatusCode,
    pub(super) reason: &'static str,
}
impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"error": self.reason}))).into_response()
    }
}

/// Open a store. A database must already have this binary's schema (run `migrate`).
pub async fn open_store(config: &StoreConfig, key: &Path) -> Result<Arc<Store>> {
    Ok(Arc::new(match config {
        StoreConfig::File(state) => Store::File(Box::new(store::FileStore::open(state, key)?)),
        StoreConfig::Postgres(url) => {
            let store = store::PostgresStore::connect(url).await?;
            store.check_schema().await?;
            Store::Postgres(store)
        }
    }))
}

/// Create a new vault key when absent, and an empty file store.
pub fn setup(state: &Path, key: &Path) -> Result<()> {
    if key.try_exists()? {
        if vault::private_read(key)?.len() != 32 {
            bail!("vault key must contain exactly 32 bytes");
        }
    } else {
        vault::create_secret(key, &vault::random_bytes())?;
    }
    store::FileStore::create(state, key)
}

/// Apply the database schema. The migration job runs this; `serve` never does.
pub async fn migrate(url: &str) -> Result<()> {
    store::PostgresStore::connect(url).await?.migrate().await
}

fn user_id(email: &str) -> String {
    vault::digest(format!("admin\0{}", email.to_ascii_lowercase()).as_bytes())
}

pub(super) async fn add_machine(store: &Store, user: &str, name: &str) -> Result<(String, String)> {
    let token = vault::secret();
    let id = format!("{name}-{}", &vault::secret()[..12]);
    store
        .add_machine(&Machine {
            id: id.clone(),
            user: user.into(),
            token_hash: vault::digest(token.as_bytes()),
            revoked: false,
            last_seen_at: None,
        })
        .await?;
    Ok((id, token))
}

/// Enroll a machine without SSO, for an operator on the server host. Returns the machine ID
/// and its bearer token, which is shown once.
pub async fn register(store: &Store, email: &str, name: &str) -> Result<(String, String)> {
    let id = user_id(email);
    if !store
        .record_user(&id, &email.to_ascii_lowercase(), None)
        .await?
    {
        bail!("user is disabled");
    }
    add_machine(store, &id, name).await
}

/// Revoke a machine from the server host, with an audit line.
pub async fn revoke(store: &Store, key: &Path, machine: &str) -> Result<()> {
    if !store.revoke_machine(machine, None).await? {
        bail!("machine not found");
    }
    audit::record(
        store,
        key,
        &audit::Event {
            operation: "revoke",
            machine: "operator",
            account: "-",
            result: "ok",
            rotated: None,
            target: Some(machine),
            reason: None,
            actor: None,
        },
    )
    .await
}

pub async fn set_user(store: &Store, email: &str, enabled: bool) -> Result<()> {
    if !store.set_user_enabled(email, enabled).await? {
        bail!("user not found");
    }
    Ok(())
}

/// Company-email eligibility shared by machine authorization and local issuance.
pub fn allowed_user(allowed: &[String], email: &str) -> bool {
    allowed.iter().any(|a| a.eq_ignore_ascii_case(email))
}

impl Server {
    pub async fn open(config: Config) -> Result<Arc<Self>> {
        if config.allowed_users.is_empty()
            && config.sso.as_ref().is_none_or(|s| s.workspace.is_none())
        {
            bail!("at least one allowed company email or SSO workspace is required");
        }
        if config
            .allowed_users
            .iter()
            .any(|u| !u.contains('@') || u.trim() != u)
        {
            bail!("at least one allowed company email is required");
        }
        let store = open_store(&config.store, &config.key).await?;
        let engine = Engine::with_store(store, &config.key, config.endpoints)?;
        let sso = match config.sso {
            Some(sso) => Some(enrollment::Sso::load(sso).await?),
            None => None,
        };
        Ok(Arc::new(Self {
            key: config.key,
            engine: Arc::new(engine),
            sso,
            allowed: config
                .allowed_users
                .iter()
                .map(|u| u.to_ascii_lowercase())
                .collect(),
            failures: Arc::new(StdMutex::new(BTreeMap::new())),
            seen_writes: SeenWrites::default(),
            work: Arc::new(Semaphore::new(64)),
            usage_work: Arc::new(Semaphore::new(1)),
            draining: AtomicBool::new(false),
        }))
    }
    pub fn store(&self) -> &Store {
        self.engine.store()
    }
    /// Ready for new work: not draining, and the store answers. `/ready` and the home page
    /// badge both use this, so they never disagree.
    pub(super) async fn ready(&self) -> bool {
        !self.draining.load(Ordering::Acquire) && self.store().ready().await.is_ok()
    }
    #[cfg(test)]
    pub(super) fn begin_drain(&self) {
        self.draining.store(true, Ordering::Release);
    }
    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }
    pub(super) fn browser_resets_enabled(&self) -> bool {
        std::env::var("CLAUDECTL_CENTRAL_BROWSER_RESETS").as_deref() == Ok("1")
    }
    /// The public origin, when company SSO is configured.
    pub(super) fn public_url(&self) -> Option<&str> {
        self.sso.as_ref().map(enrollment::Sso::public_url)
    }
    pub(super) fn seal<T: serde::Serialize>(&self, value: &T) -> Result<Vec<u8>> {
        vault::encrypt(&self.key, &serde_json::to_vec(value)?)
    }
    pub(super) fn unseal<T: serde::de::DeserializeOwned>(&self, bytes: &[u8]) -> Result<T> {
        Ok(serde_json::from_slice(&vault::decrypt(&self.key, bytes)?)?)
    }
    pub(super) fn error(&self, status: StatusCode, reason: &'static str) -> HttpError {
        self.record_failure(status, reason);
        HttpError { status, reason }
    }
    pub(super) fn login_error(
        &self,
        status: StatusCode,
        operation: &'static str,
        reason: &'static str,
        error: &anyhow::Error,
    ) -> HttpError {
        let error = engine::login_diagnostic(error);
        eprintln!(
            "{}",
            json!({"operation":operation, "reason":reason, "error":format!("{error:#}")})
        );
        self.error(status, reason)
    }
    /// Count one failed attempt and log it. The request itself may still succeed.
    fn record_failure(&self, status: StatusCode, reason: &'static str) {
        self.record_failure_for(status, reason, None);
    }
    /// As `record_failure`, with the account ID in the log line (never in the metric label).
    fn record_failure_for(&self, status: StatusCode, reason: &'static str, account: Option<&str>) {
        {
            let mut failures = self.failures.lock().expect("metrics lock");
            let failure = failures.entry(reason).or_default();
            failure.0 += 1;
            failure.1 = chrono::Utc::now().timestamp();
        }
        eprintln!("{}", failure_line(status, reason, account));
    }
    pub(super) fn allowed(&self, email: &str) -> bool {
        allowed_user(&self.allowed, email)
    }
    /// Only a verified sign-in can establish workspace membership.
    pub(super) fn allowed_identity(&self, email: &str, workspace: Option<&str>) -> bool {
        self.allowed(email) || self.verified_workspace(email, workspace).is_some()
    }

    fn verified_workspace(&self, email: &str, workspace: Option<&str>) -> Option<&Workspace> {
        let domain = workspace?;
        self.sso
            .as_ref()?
            .workspace(email)
            .filter(|w| w.domain.eq_ignore_ascii_case(domain))
    }

    pub(super) fn loan_workspace(&self, email: &str) -> Option<&Workspace> {
        self.sso.as_ref()?.workspace(email).filter(|w| w.show_loans)
    }
    fn bearer<'h>(&self, headers: &'h HeaderMap) -> Result<&'h str, HttpError> {
        headers
            .get("authorization")
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .ok_or_else(|| self.error(StatusCode::UNAUTHORIZED, "unauthorized"))
    }
    async fn authorize(&self, headers: &HeaderMap) -> Result<Machine, HttpError> {
        let bearer = self.bearer(headers)?;
        let machine = self
            .check_machine(&vault::digest(bearer.as_bytes()))
            .await
            .map_err(|e| self.error(e.status, e.reason))?;
        self.seen(&machine);
        Ok(machine)
    }
    /// A revoked issuer is an expected omission during a catalog read. The caller
    /// records a failure only when this check actually refuses the request.
    async fn check_machine(&self, token_hash: &str) -> Result<Machine, HttpError> {
        let unavailable = |_| HttpError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            reason: "registry_unavailable",
        };
        let machine = self
            .store()
            .machine_by_token(token_hash)
            .await
            .map_err(unavailable)?
            .filter(|m| !m.revoked)
            .ok_or(HttpError {
                status: StatusCode::UNAUTHORIZED,
                reason: "unauthorized",
            })?;
        let user = self
            .store()
            .user(&machine.user)
            .await
            .map_err(unavailable)?
            .filter(|u| u.enabled)
            .ok_or(HttpError {
                status: StatusCode::FORBIDDEN,
                reason: "user_disabled",
            })?;
        let allowed = if machine.id == "shared-service-account" {
            self.allowed(&user.email)
        } else {
            self.allowed_identity(&user.email, user.workspace.as_deref())
        };
        if !allowed {
            return Err(HttpError {
                status: StatusCode::FORBIDDEN,
                reason: "user_not_allowed",
            });
        }
        Ok(machine)
    }
    /// Record the machine's last-seen time off the request path, only when the stored one is
    /// older than `SEEN_EVERY_MS` (the store checks again). A failed write never fails the
    /// request; it counts as `machine_seen_store`.
    fn seen(&self, machine: &Machine) {
        let now = chrono::Utc::now().timestamp_millis();
        if machine
            .last_seen_at
            .is_some_and(|at| at >= now - store::SEEN_EVERY_MS)
        {
            return;
        }
        // One write per machine at a time; the SQL guard still keeps replicas apart.
        let Some(slot) = self.seen_writes.begin(&machine.id) else {
            return;
        };
        let (store, failures, id) = (
            self.engine.store().clone(),
            self.failures.clone(),
            machine.id.clone(),
        );
        tokio::spawn(async move {
            let _slot = slot;
            if let Err(error) = store.seen_machine(&id, now).await {
                {
                    let mut failures = failures.lock().expect("metrics lock");
                    let failure = failures.entry("machine_seen_store").or_default();
                    failure.0 += 1;
                    failure.1 = chrono::Utc::now().timestamp();
                }
                eprintln!(
                    "{}",
                    json!({"operation":"machine_seen","stage":"store","reason":"machine_seen_store",
                        "machine":id,"error":format!("{error:#}")})
                );
            }
        });
    }
    fn engine_error(&self, error: &anyhow::Error, fallback: &'static str) -> HttpError {
        if error.downcast_ref::<audit::AuditUnavailable>().is_some() {
            self.error(StatusCode::SERVICE_UNAVAILABLE, "audit_unavailable")
        } else if error.downcast_ref::<Gone>().is_some() {
            self.error(StatusCode::GONE, "account_deleted")
        } else if error.downcast_ref::<RefreshInProgress>().is_some() {
            self.error(StatusCode::SERVICE_UNAVAILABLE, "refresh_in_progress")
        } else if error.downcast_ref::<Unrotated>().is_some() {
            self.error(StatusCode::CONFLICT, "refresh_token_not_rotated")
        } else if error.downcast_ref::<Superseded>().is_some() {
            self.error(StatusCode::CONFLICT, "migration_superseded")
        } else if error.downcast_ref::<NotFound>().is_some() {
            self.error(StatusCode::NOT_FOUND, "account_not_found")
        // Before ExpiredRefreshFailed: a usage read can carry both, and its new grant is valid.
        } else if error.downcast_ref::<AccountUnverified>().is_some() {
            self.error(StatusCode::SERVICE_UNAVAILABLE, "account_unverified")
        } else if error.downcast_ref::<ExpiredRefreshFailed>().is_some() {
            self.error(
                StatusCode::SERVICE_UNAVAILABLE,
                "account_unavailable_or_login_required",
            )
        } else {
            self.error(StatusCode::SERVICE_UNAVAILABLE, fallback)
        }
    }
    async fn audit(&self, event: &audit::Event<'_>) -> Result<(), HttpError> {
        self.engine
            .audit(event)
            .await
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "audit_unavailable"))
    }
    /// Run engine work on its own task so a dropped request cannot cancel a refresh midway.
    async fn run<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<Result<T>, HttpError> {
        let permit = self
            .work
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "server_stopping"))?;
        tokio::spawn(async move {
            let _permit = permit;
            work.await
        })
        .await
        .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))
    }
    async fn read_usage(
        &self,
        machine: &loans::Caller,
        id: &str,
        cached: bool,
        deadline: tokio::time::Instant,
    ) -> Result<Result<engine::Usage>, HttpError> {
        let usage_permit = if cached {
            None
        } else {
            match tokio::time::timeout_at(deadline, self.usage_work.clone().acquire_owned()).await {
                Ok(permit) => {
                    Some(permit.map_err(|_| {
                        self.error(StatusCode::SERVICE_UNAVAILABLE, "server_stopping")
                    })?)
                }
                Err(_) => return Ok(self.engine.usage_while_refreshing(&machine.user, id).await),
            }
        };
        let engine = self.engine.clone();
        let (user, machine_id, account) = (machine.user.clone(), machine.id.clone(), id.to_owned());
        let work = self.run(async move {
            // A dropped HTTP caller must not release admission or cancel grant persistence.
            let _usage_permit = usage_permit;
            engine
                .usage_for_until(&user, &machine_id, &account, cached, deadline)
                .await
        });
        if cached {
            return work.await;
        }
        match tokio::time::timeout_at(deadline, work).await {
            Ok(result) => result,
            // Server::run keeps already-started work alive; this read only returns its cache.
            Err(_) => Ok(self.engine.usage_while_refreshing(&machine.user, id).await),
        }
    }
    /// Wait until every running engine task has finished.
    async fn drain(&self) {
        let _all = self.work.acquire_many(64).await;
    }
}

type Shared = State<Arc<Server>>;
type Body<T> = Result<Json<T>, axum::extract::rejection::JsonRejection>;

fn private<T: serde::Serialize>(value: T) -> Response {
    ([("cache-control", "no-store")], Json(value)).into_response()
}
/// One failed-request log line. The account ID, when known, says which account failed.
fn failure_line(status: StatusCode, reason: &str, account: Option<&str>) -> Value {
    let mut line =
        json!({"operation":"request","stage":"http","reason":reason,"status":status.as_u16()});
    if let Some(account) = account {
        line["account"] = json!(account);
    }
    line
}
fn body<T>(server: &Server, body: Body<T>) -> Result<T, HttpError> {
    body.map(|Json(v)| v)
        .map_err(|_| server.error(StatusCode::BAD_REQUEST, "invalid_request"))
}

async fn me(State(server): Shared, headers: HeaderMap) -> Result<Response, HttpError> {
    let machine = server.account_caller(&headers, None).await?;
    Ok(private(json!({"id": machine.user, "machine": machine.id})))
}
async fn machines(State(server): Shared, headers: HeaderMap) -> Result<Response, HttpError> {
    let current = server.authorize(&headers).await?;
    let machines = server
        .store()
        .machines(&current.user)
        .await
        .map_err(|_| server.error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable"))?;
    Ok(private(
        machines
            .into_iter()
            .map(|m| json!({"id": m.id, "revoked": m.revoked, "last_seen_at": m.last_seen_at}))
            .collect::<Vec<_>>(),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeMachine {
    id: String,
}
async fn revoke_machine(
    State(server): Shared,
    headers: HeaderMap,
    input: Body<RevokeMachine>,
) -> Result<StatusCode, HttpError> {
    let current = server.authorize(&headers).await?;
    let input = body(&server, input)?;
    if !server
        .store()
        .revoke_machine(&input.id, Some(&current.user))
        .await
        .map_err(|_| server.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?
    {
        return Err(server.error(StatusCode::NOT_FOUND, "machine_not_found"));
    }
    server
        .audit(&audit::Event {
            operation: "revoke",
            machine: &current.id,
            account: "-",
            result: "ok",
            rotated: None,
            target: Some(&input.id),
            reason: None,
            actor: None,
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn accounts(State(server): Shared, headers: HeaderMap) -> Result<Response, HttpError> {
    let machine = server.account_caller(&headers, None).await?;
    let include_loans = machine.account.is_none() && machine.id != "shared-service-account";
    let mut accounts = match machine.account {
        Some(row) => server.engine.account_summary(row).map(|a| vec![a]),
        None => server.engine.accounts(&machine.user).await,
    }
    .map_err(|e| server.engine_error(&e, "registry_unavailable"))?;
    if include_loans {
        for borrowed in server.loan_listing(&machine.user, true).await?.borrowed {
            accounts.push(borrowed.account(&server)?);
        }
    }
    Ok(private(accounts))
}

#[derive(serde::Serialize)]
struct ResetAccount {
    alias: String,
    account_id: String,
    available: bool,
    stale: bool,
    exhausted: Vec<String>,
    offers: Vec<crate::limit_resets::OfferSummary>,
}

/// Read the same cached usage projection used by the dashboard. Redemption remains a
/// separate endpoint so a listing can never spend an offer.
async fn resets(State(server): Shared, headers: HeaderMap) -> Result<Response, HttpError> {
    if !server.browser_resets_enabled() {
        return Err(server.error(StatusCode::NOT_FOUND, "not_found"));
    }
    let machine = server.authorize(&headers).await?;
    if machine.id == "shared-service-account" {
        return Err(server.error(StatusCode::FORBIDDEN, "service_account_reset_refused"));
    }
    let accounts = server
        .engine
        .accounts(&machine.user)
        .await
        .map_err(|_| server.error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable"))?;
    let usages = server
        .engine
        .cached_usages(&machine.user)
        .await
        .map_err(|_| server.error(StatusCode::SERVICE_UNAVAILABLE, "usage_unavailable"))?;
    let now = chrono::Utc::now().timestamp();
    let rows = accounts
        .into_iter()
        .map(|account| {
            let usage = usages
                .get(&account.account_id)
                .and_then(|result| result.as_ref().ok());
            let parsed = usage
                .and_then(|usage| usage.data.as_ref())
                .and_then(|data| {
                    serde_json::from_value::<crate::api::UsageResponse>(data.clone()).ok()
                });
            let mut exhausted = parsed
                .as_ref()
                .map(crate::limit_resets::exhausted_windows)
                .unwrap_or_default()
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if let Some(stored) = usage {
                for window in &stored.reset_windows {
                    if !exhausted.iter().any(|current| current == window) {
                        exhausted.push(window.clone());
                    }
                }
            }
            let stale = usage.is_none_or(|usage| {
                usage.stale
                    || usage.error.is_some()
                    || now.saturating_mul(1000) >= usage.next_retry_at
                    || usage
                        .observed_at
                        .is_some_and(|at| at > now.saturating_mul(1000).saturating_add(300_000))
                    || usage.selected_offer_expired_at(now)
            });
            let offers = usage
                .filter(|stored| {
                    !stale
                        && stored.reset_grant_id.is_some()
                        && !stored.selected_offer_expired_at(now)
                })
                .map(|stored| {
                    stored
                        .reset_offers
                        .iter()
                        .filter(|offer| {
                            (!offer.use_requires_limit || stored.reset_at_limit != Some(false))
                                && offer.expiry().is_none_or(|at| at > now)
                        })
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            ResetAccount {
                alias: account.alias,
                account_id: account.account_id,
                available: account.available,
                stale,
                exhausted,
                offers,
            }
        })
        .collect::<Vec<_>>();
    Ok(private(json!({"accounts": rows})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetRedeem {
    account_id: String,
}

async fn redeem_reset(
    State(server): Shared,
    headers: HeaderMap,
    input: Body<ResetRedeem>,
) -> Result<Response, HttpError> {
    if !server.browser_resets_enabled() {
        return Err(server.error(StatusCode::NOT_FOUND, "not_found"));
    }
    let machine = server.authorize(&headers).await?;
    if machine.id == "shared-service-account" {
        return Err(server.error(StatusCode::FORBIDDEN, "service_account_reset_refused"));
    }
    let input = body(&server, input)?;
    let engine = server.engine.clone();
    let user = machine.user.clone();
    let machine_id = machine.id.clone();
    let account_id = input.account_id.clone();
    let log_machine = machine_id.clone();
    let log_account = account_id.clone();
    let result = server
        .run(async move {
            engine
                .apply_reset_for_machine(
                    &user,
                    &machine_id,
                    &format!("machine:{machine_id}"),
                    &account_id,
                )
                .await
        })
        .await?
        .map_err(|error| {
            eprintln!(
                "{}",
                json!({"operation":"account_reset","stage":"machine","reason":"reset_unavailable",
                    "machine": log_machine, "account": log_account, "error": error.to_string()})
            );
            server.engine_error(&error, "reset_unavailable")
        })?;
    server.authorize(&headers).await?;
    Ok(private(json!({"result": result})))
}
async fn delete_account(
    State(server): Shared,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Result<StatusCode, HttpError> {
    let machine = server.authorize(&headers).await?;
    server
        .engine
        .remove(&machine.user, &machine.id, &id)
        .await
        .map_err(|e| {
            if e.downcast_ref::<Gone>().is_some() {
                server.error(StatusCode::GONE, "account_deleted")
            } else if e.downcast_ref::<NotFound>().is_some() {
                server.error(StatusCode::NOT_FOUND, "account_not_found")
            } else {
                server.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed")
            }
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Token {
    account_id: String,
    #[serde(default)]
    previous_revision: Option<String>,
    /// Watch for a new revision without refreshing a usable token (SAW-12610).
    #[serde(default)]
    observe: bool,
    #[serde(default)]
    own_login: bool,
}
async fn token(
    State(server): Shared,
    headers: HeaderMap,
    input: Body<Token>,
) -> Result<Response, HttpError> {
    // Authenticate before reporting malformed input, including requests without a token.
    let requested = input.as_ref().ok().map(|value| value.account_id.as_str());
    let machine = server.account_caller(&headers, requested).await?;
    let input = body(&server, input)?;
    if input.own_login && !machine.linked {
        return Err(server.error(StatusCode::FORBIDDEN, "loan_login_changed"));
    }
    if !machine.linked && machine.account.is_some() && input.previous_revision.is_some() {
        return Err(server.error(StatusCode::FORBIDDEN, "loan_cannot_force_refresh"));
    }
    let engine = server.engine.clone();
    let (user, machine_id) = (machine.user.clone(), machine.id.clone());
    let account = machine.source_id(&input.account_id).to_owned();
    let mut access = server
        .run(async move {
            if input.observe {
                engine.observe_for(&user, &machine_id, &account).await
            } else {
                engine
                    .acquire_for(
                        &user,
                        &machine_id,
                        &account,
                        input.previous_revision.as_deref(),
                    )
                    .await
            }
        })
        .await?
        .map_err(|e| server.engine_error(&e, "account_unavailable_or_login_required"))?;
    // A machine revoked while the refresh ran gets nothing.
    let authorized = server
        .account_caller(&headers, Some(&input.account_id))
        .await;
    server
        .audit(&audit::Event {
            operation: "issue",
            machine: &machine.id,
            account: machine.source_id(&input.account_id),
            result: if authorized.is_ok() {
                "ok"
            } else {
                "refused_revoked"
            },
            rotated: None,
            target: crate::central::loans::borrowed_id(&input.account_id),
            reason: None,
            actor: None,
        })
        .await?;
    authorized?;
    if machine.linked {
        // An alias changes only the selector. The engine must have issued
        // credentials for the authenticated user's own provider identity.
        if access.user_id != machine.user
            || !machine.account.as_ref().is_some_and(|row| {
                row.user == access.user_id
                    && row.id == access.account_id
                    && row.account_uuid == access.identity.account_uuid
                    && row.organization_uuid == access.identity.organization_uuid
            })
        {
            return Err(server.error(StatusCode::FORBIDDEN, "loan_login_changed"));
        }
        access.account_id = input.account_id;
    }
    Ok(private(access))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Migration {
    alias: String,
    migration_id: String,
    grant: engine::Grant,
    exclusive_owner: bool,
}
async fn migrate_account(
    State(server): Shared,
    headers: HeaderMap,
    input: Body<Migration>,
) -> Result<Response, HttpError> {
    let machine = server.authorize(&headers).await?;
    let input = body(&server, input)?;
    if !input.exclusive_owner {
        return Err(server.error(StatusCode::CONFLICT, "exclusive_owner_required"));
    }
    let engine = server.engine.clone();
    let (user, machine_id) = (machine.user.clone(), machine.id.clone());
    let receipt = server
        .run(async move {
            engine
                .migrate(
                    &user,
                    &machine_id,
                    &input.alias,
                    &input.migration_id,
                    input.grant,
                )
                .await
        })
        .await?
        .map_err(|e| {
            if e.downcast_ref::<Unrotated>().is_some() {
                server.error(StatusCode::CONFLICT, "refresh_token_not_rotated")
            } else if e.downcast_ref::<Superseded>().is_some() {
                server.error(StatusCode::CONFLICT, "migration_superseded")
            } else if e.downcast_ref::<Gone>().is_some() {
                server.error(StatusCode::GONE, "account_deleted")
            } else if e.downcast_ref::<engine::AdmissionCancelled>().is_some() {
                server.error(StatusCode::CONFLICT, "migration_cancelled")
            } else {
                server.error(StatusCode::CONFLICT, "admission_refused_reconcile_receipt")
            }
        })?;
    server.authorize(&headers).await?;
    Ok(private(receipt))
}
#[derive(Deserialize)]
struct ReceiptQuery {
    migration_id: String,
}
async fn receipt(
    State(server): Shared,
    headers: HeaderMap,
    Query(input): Query<ReceiptQuery>,
) -> Result<Response, HttpError> {
    let machine = server.authorize(&headers).await?;
    let (receipt, state) = server
        .engine
        .receipt_state(&machine.user, &input.migration_id)
        .await
        .map_err(|e| server.engine_error(&e, "receipt_unavailable"))?;
    Ok(private(json!({"receipt": receipt, "state": state})))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelInput {
    alias: String,
    migration_id: String,
}
/// Cancel a migration ID before it commits. A client restores its fenced grant only after
/// this answers `cancelled`; a later import with the ID is rejected.
async fn cancel_migration(
    State(server): Shared,
    headers: HeaderMap,
    body: Body<CancelInput>,
) -> Result<Response, HttpError> {
    let machine = server.authorize(&headers).await?;
    let input = self::body(&server, body)?;
    match server
        .engine
        .cancel_migration(&machine.user, &input.alias, &input.migration_id)
        .await
        .map_err(|e| server.engine_error(&e, "cancel_unavailable"))?
    {
        crate::server::store::CancelOutcome::Cancelled => {
            Ok(private(json!({"state": "cancelled"})))
        }
        crate::server::store::CancelOutcome::Admitted => {
            Err(server.error(StatusCode::CONFLICT, "migration_admitted"))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UsageQuery {
    account_id: String,
    #[serde(default)]
    cached: bool,
    #[serde(default)]
    own_login: bool,
}
async fn usage(
    State(server): Shared,
    headers: HeaderMap,
    Query(input): Query<UsageQuery>,
) -> Result<Response, HttpError> {
    let deadline = tokio::time::Instant::now() + engine::USAGE_BUDGET;
    let machine = server
        .account_caller(&headers, Some(&input.account_id))
        .await?;
    if input.own_login && !machine.linked {
        return Err(server.error(StatusCode::FORBIDDEN, "loan_login_changed"));
    }
    let account = machine.source_id(&input.account_id);
    let result = server
        .read_usage(&machine, account, input.cached, deadline)
        .await?
        .map_err(|e| server.engine_error(&e, "usage_unavailable"))?;
    if let Some(reason) = result.failure {
        server.record_failure_for(StatusCode::SERVICE_UNAVAILABLE, reason, Some(account));
    }
    server
        .account_caller(&headers, Some(&input.account_id))
        .await?;
    Ok(private(json!({
        "data": result.data,
        "observed_at": result.observed_at,
        "next_retry_at": result.next_retry_at,
        "stale": result.stale,
        "error": result.error,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginStart {
    alias: String,
    #[serde(default)]
    renew: bool,
}
async fn login_start(
    State(server): Shared,
    headers: HeaderMap,
    input: Body<LoginStart>,
) -> Result<Response, HttpError> {
    let machine = server.authorize(&headers).await?;
    let input = body(&server, input)?;
    let login = server
        .engine
        .start_login(&machine.user, &machine.id, &input.alias, input.renew)
        .await
        .map_err(|_| server.error(StatusCode::CONFLICT, "login_refused"))?;
    Ok(private(login))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginComplete {
    id: String,
    code: String,
}
async fn login_complete(
    State(server): Shared,
    headers: HeaderMap,
    input: Body<LoginComplete>,
) -> Result<Response, HttpError> {
    let machine = server.authorize(&headers).await?;
    let input = body(&server, input)?;
    let engine = server.engine.clone();
    let result = server
        .run(async move {
            engine
                .finish_login(&machine.user, &machine.id, &input.id, &input.code)
                .await
        })
        .await?
        .map_err(|error| {
            // Keep the v2 machine protocol's fallback for incomplete input and a
            // missing flow. The browser can offer more specific recovery steps.
            let reason = match engine::login_reason(&error) {
                "login_invalid_code" | "login_not_completed" => "login_incomplete_grant_retained",
                reason => reason,
            };
            server.login_error(StatusCode::CONFLICT, "login_complete", reason, &error)
        })?;
    server.authorize(&headers).await?;
    Ok(private(result))
}

async fn health() -> StatusCode {
    StatusCode::OK
}
async fn ready(State(server): Shared) -> StatusCode {
    if server.ready().await {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}
async fn metrics(State(server): Shared) -> Result<Response, HttpError> {
    let output: String = server
        .failures
        .lock()
        .expect("metrics lock")
        .iter()
        .map(|(reason, (count, last))| {
            format!(
                "claudectl_server_failed_requests_total{{reason=\"{reason}\"}} {count}\nclaudectl_server_last_failure_timestamp_seconds{{reason=\"{reason}\"}} {last}\n"
            )
        })
        .collect();
    let rotations: String = server
        .engine
        .rotations()
        .iter()
        .zip(server.engine.last_rotations())
        .map(|((reason, count), (_, last))| {
            format!(
                "claudectl_token_rotations_total{{reason=\"{reason}\"}} {count}\nclaudectl_token_last_rotation_timestamp_seconds{{reason=\"{reason}\"}} {last}\n"
            )
        })
        .collect();
    let output = output + &rotations;
    Ok((
        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
        output,
    )
        .into_response())
}

pub fn router(server: Arc<Server>) -> Router {
    let routes = Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route("/metrics", get(metrics))
        .route("/v1/me", get(me))
        .route("/v1/devices", get(machines))
        .route("/v1/devices/revoke", post(revoke_machine))
        .route("/v2/anthropic/loans", get(loans::list).post(loans::lend))
        .route("/v2/anthropic/loans/link", post(loans::link))
        .route("/v2/anthropic/loans/end", post(loans::end))
        .route("/v2/anthropic/accounts", get(accounts))
        .route("/v2/anthropic/resets", get(resets))
        .route("/v2/anthropic/resets/redeem", post(redeem_reset))
        .route("/v2/anthropic/accounts/{id}", delete(delete_account))
        .route("/v2/anthropic/token", post(token))
        .route("/v2/anthropic/usage", get(usage))
        .route("/v2/anthropic/login/start", post(login_start))
        .route("/v2/anthropic/login/complete", post(login_complete))
        .route(
            "/v2/anthropic/migrations",
            post(migrate_account).get(receipt),
        )
        .route("/v2/anthropic/migrations/cancel", post(cancel_migration));
    let routes = enrollment::routes(routes);
    // The home page and dashboard sign in through company SSO; without it they do not exist.
    let routes = if server.sso.is_some() {
        dashboard::routes(routes)
    } else {
        routes
    };
    routes.with_state(server)
}

/// Serve until SIGTERM or Ctrl-C. A network listener needs an HTTPS public origin and
/// company SSO.
pub async fn serve(config: Config, listen: std::net::SocketAddr) -> Result<()> {
    let public_url = config.sso.as_ref().map(|s| s.public_url.clone());
    if !listen.ip().is_loopback() {
        let Some(public_url) = public_url else {
            bail!("a network listener requires company SSO configuration");
        };
        if reqwest::Url::parse(&public_url)?.scheme() != "https" {
            bail!("a network listener requires an HTTPS public origin");
        }
    }
    let server = Server::open(config).await?;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    eprintln!(
        "{}",
        json!({"operation":"serve","stage":"listening","address":listener.local_addr()?.to_string()})
    );
    serve_until(server, listener, async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    })
    .await
}

/// Serve until `stop` resolves, then drain: readiness fails, new connections stop, and
/// in-flight requests and engine work finish and persist before this returns. Each refresh
/// releases its lease when it finishes.
pub async fn serve_until(
    server: Arc<Server>,
    listener: tokio::net::TcpListener,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let draining = server.clone();
    axum::serve(listener, router(server.clone()))
        .with_graceful_shutdown(async move {
            stop.await;
            draining.draining.store(true, Ordering::Release);
            eprintln!("{}", json!({"operation":"serve","stage":"draining"}));
        })
        .await?;
    server.drain().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_has_at_most_one_last_seen_write_in_flight() {
        let pending = SeenWrites::default();
        let first = pending.begin("mac-1").expect("first write");
        assert!(pending.begin("mac-1").is_none(), "a second write waits");
        assert!(pending.begin("mac-2").is_some(), "other machines are free");
        drop(first);
        assert!(
            pending.begin("mac-1").is_some(),
            "free again after the write"
        );
    }

    #[test]
    fn a_usage_failure_log_line_names_the_account() {
        let line = failure_line(
            StatusCode::SERVICE_UNAVAILABLE,
            "usage_login_required",
            Some("acct-1"),
        );
        assert_eq!(
            line,
            json!({"operation":"request","stage":"http","reason":"usage_login_required","status":503,"account":"acct-1"})
        );
        let plain = failure_line(StatusCode::BAD_REQUEST, "invalid_request", None);
        assert!(plain.get("account").is_none());
    }
}

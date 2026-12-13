use std::time::Duration;

use anyhow::Result;
use claudectl::api::{self, UsageResponse, UsageWindow};
use claudectl::auth_store::AuthStore;
use claudectl::config;
use claudectl::output;
use claudectl::profile;
use claudectl::usage_cache::{FetchMode, Snapshot, UsageCache};
use comfy_table::{
    Attribute, Cell, Color, Table,
    modifiers::UTF8_ROUND_CORNERS,
    presets::{UTF8_FULL, UTF8_FULL_CONDENSED},
};

/// One profile's fetched usage, shared by `status` and `use` auto-select.
#[derive(Default)]
pub struct FetchedUsage {
    pub snapshot: Snapshot,
    pub alias: String,
    pub identity: Option<profile::ProfileIdentity>,
    pub label: Option<String>,
    /// `subscriptionType` from the saved credentials, such as "max" or "team".
    pub plan: Option<String>,
    pub usage: Option<UsageResponse>,
    pub token_expiry_secs: Option<i64>,
    pub is_active: bool,
    pub error: Option<String>,
    /// The account lives on the account server: a migrated profile, or a server row.
    pub on_server: bool,
}

struct AccountStatus {
    snapshot: Snapshot,
    alias: String,
    label: Option<String>,
    h5_pct: Option<f64>,
    d7_pct: Option<f64>,
    h5_reset: String,
    d7_reset: String,
    opus_pct: Option<f64>,
    sonnet_pct: Option<f64>,
    fable_pct: Option<f64>,
    has_fable_limit: bool,
    token_expiry_secs: Option<i64>,
    is_active: bool,
    is_error: bool,
    error_msg: String,
    on_server: bool,
}

impl AccountStatus {
    /// Lower is more available. Mirrors codexctl's ordering semantics.
    fn availability_score(&self) -> f64 {
        if self.is_error {
            return 1000.0;
        }
        let h5 = self.h5_pct.unwrap_or(0.0);
        let d7 = self.d7_pct.unwrap_or(0.0);
        if h5 >= 100.0 && d7 >= 100.0 {
            return 900.0;
        }
        if d7 >= 100.0 {
            return 700.0 + h5;
        }
        if h5 >= 100.0 {
            return 500.0 + d7;
        }
        h5 * 2.0 + d7
    }
}

/// `claudectl status`. A reader that closes stdout early (`| head -n1`) ends it as a success.
pub fn run(alias: Option<&str>, mode: FetchMode, details: bool, json: bool) -> Result<()> {
    claudectl::output::finish(render(alias, mode, details, json))
}

fn render(alias: Option<&str>, mode: FetchMode, details: bool, json: bool) -> Result<()> {
    let paths = config::default_paths()?;
    let service = claudectl::central::service_account::configured();
    // The short names the compact view shows (`amir2`) name accounts here too.
    let resolved = alias
        .map(|name| {
            if service {
                claudectl::central::Client::load(&paths)?
                    .account(name)
                    .map(|a| a.alias)
            } else {
                resolve_name(&paths, name, mode == FetchMode::Cached)
            }
        })
        .transpose()?;
    let alias = resolved.as_deref();
    // An alias may exist only on the server.
    let (mut local, local_error) = match if service {
        Ok(vec![])
    } else {
        fetch_usages(alias, mode)
    } {
        Ok(fetched) => (fetched, None),
        Err(error) if alias.is_some() => (vec![], Some(error)),
        Err(error) => return Err(error),
    };
    let known: Vec<String> = local
        .iter()
        .filter(|f| f.on_server)
        .map(|f| f.alias.clone())
        .collect();
    let view = claudectl::central::server_view(&paths, mode == FetchMode::Cached, &known, alias);
    if service && let claudectl::central::ServerView::Unreachable { error, .. } = &view {
        anyhow::bail!("{error}");
    }
    let mut remote = server_rows(&view);
    if let Some(alias) = alias {
        remote.retain(|f| f.alias.eq_ignore_ascii_case(alias));
    }
    if let Some(error) = local_error
        && remote.is_empty()
    {
        return Err(error);
    }
    #[cfg(unix)]
    {
        use claudectl::central::shim;
        let path = std::env::var_os("PATH").unwrap_or_default();
        if let Some(dir) = shim::active_dir(&path) {
            let selected = shim::status(&dir, &path)?;
            // The live local login retains its refresh ownership and repair instructions.
            if !selected.local && selected.real_ok && selected.claudectl_ok {
                let aliases: Vec<_> = remote
                    .iter()
                    .map(|account| account.alias.as_str())
                    .collect();
                let resolved = selected.alias.as_deref().and_then(|alias| {
                    claudectl::accounts::resolve(alias, &aliases)
                        .ok()
                        .map(str::to_owned)
                });
                for account in &mut remote {
                    account.is_active = resolved
                        .as_ref()
                        .is_some_and(|alias| alias.eq_ignore_ascii_case(&account.alias));
                }
            }
        }
    }
    // The server's account list is authoritative: a migrated alias it no longer has was
    // removed there.
    if let claudectl::central::ServerView::Rows(_) = &view {
        for f in local.iter_mut().filter(|f| f.on_server) {
            if !remote
                .iter()
                .any(|r| r.alias.eq_ignore_ascii_case(&f.alias))
            {
                f.error = Some(NOT_ON_SERVER.into());
            }
        }
    }
    if json {
        let now = chrono::Utc::now().timestamp();
        let mut report = report_json(&local, &view, &remote, now, alias.is_some());
        #[cfg(unix)]
        {
            report["sessions"] = serde_json::json!(deferred_status(&paths));
        }
        output::print(&format!("{}\n", serde_json::to_string_pretty(&report)?))?;
        return Ok(());
    }
    // A migrated alias shows once: as its server row.
    let fetched: Vec<&FetchedUsage> = local
        .iter()
        .filter(|f| {
            !(f.on_server
                && remote
                    .iter()
                    .any(|r| r.alias.eq_ignore_ascii_case(&f.alias)))
        })
        .chain(&remote)
        .collect();
    if !details {
        output::print(&compact(
            &fetched,
            chrono::Utc::now().timestamp(),
            alias.is_some(),
        ))?;
        print_restart_status(&paths)?;
        return Ok(());
    }
    if fetched.is_empty() {
        output::print("no profiles saved. Use 'claudectl save' or 'claudectl login <alias>'.\n")?;
        print_restart_status(&paths)?;
        return Ok(());
    }

    let reset_notes = limit_reset_notes(&fetched, chrono::Utc::now().timestamp());
    let mut accounts: Vec<AccountStatus> = fetched.into_iter().map(to_account_status).collect();
    accounts.sort_by(|a, b| {
        a.availability_score()
            .partial_cmp(&b.availability_score())
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    output::print(&fetched_at())?;
    output::print(&details_table(&accounts))?;
    output::print(&reset_notes)?;
    print_restart_status(&paths)?;
    Ok(())
}

fn print_restart_status(paths: &config::Paths) -> Result<()> {
    #[cfg(unix)]
    for session in deferred_status(paths) {
        output::print(&format!(
            "{}: restart deferred: {} ({})\n",
            session["run"].as_str().unwrap_or("unknown"),
            session["reason"].as_str().unwrap_or("evidence_unknown"),
            session["stage"].as_str().unwrap_or("blocked")
        ))?;
    }
    #[cfg(not(unix))]
    let _ = paths;
    Ok(())
}

#[cfg(unix)]
fn deferred_status(paths: &config::Paths) -> Vec<serde_json::Value> {
    match claudectl::central::restart_gate::deferred_sessions(paths) {
        Ok(rows) => rows,
        Err(_) => vec![serde_json::json!({
            "run": "unknown",
            "deferred": true,
            "reason": "evidence_unknown",
            "stage": "blocked",
            "attention_required": true
        })],
    }
}

/// The status error of a profile whose account moved to the account server.
const MIGRATED: &str = "migrated to the account server";
/// The status error of a server account when the server did not answer.
const UNREACHABLE: &str = "account server unreachable";
/// The status error of a server account when the server refused this machine.
const REFUSED: &str = "account server refused this machine";
/// The status error of a migrated alias the server no longer has.
const NOT_ON_SERVER: &str = "not on the account server";
/// The status error of a profile fenced for a migration that has no receipt yet.
const PENDING: &str = "server migration pending";

/// Server accounts as status rows. When the server does not answer, the accounts this
/// machine knows stand in for them.
pub fn server_rows(view: &claudectl::central::ServerView) -> Vec<FetchedUsage> {
    use claudectl::central::ServerView;
    match view {
        ServerView::NotConnected => vec![],
        ServerView::Unreachable {
            error,
            rejected,
            aliases,
        } => aliases
            .iter()
            .map(|alias| FetchedUsage {
                alias: alias.clone(),
                error: Some(format!(
                    "{}: {error}",
                    if *rejected { REFUSED } else { UNREACHABLE }
                )),
                on_server: true,
                ..FetchedUsage::default()
            })
            .collect(),
        ServerView::Rows(rows) => rows
            .iter()
            .map(|row| {
                let mut fetched = FetchedUsage {
                    alias: row.alias.clone(),
                    on_server: true,
                    ..FetchedUsage::default()
                };
                match &row.usage {
                    Ok(usage) => {
                        let parsed: Option<UsageResponse> = usage
                            .data
                            .clone()
                            .and_then(|data| serde_json::from_value(data).ok());
                        fetched.plan = parsed.as_ref().and_then(|u| u.subscription_type.clone());
                        let observed = usage.observed_at.map(|ms| ms / 1000);
                        fetched.snapshot = Snapshot {
                            usage: parsed.clone(),
                            fetched_at: observed,
                            next_fetch_at: Some(usage.next_retry_at / 1000),
                            source: "server",
                            error: None,
                            fresh: !usage.stale,
                            // The server's own freshness window: 5 minutes.
                            valid_until: observed.map(|at| at + 300),
                        };
                        fetched.usage = parsed;
                        fetched.error = usage
                            .error
                            .as_ref()
                            .map(|error| format!("account server: {error}"));
                    }
                    Err(error) => fetched.error = Some(format!("account server: {error}")),
                }
                if !row.available && fetched.error.is_none() {
                    fetched.error = Some("unavailable on the account server".into());
                }
                fetched
            })
            .collect(),
    }
}

/// The additive `server` key of `status --json`.
fn server_json(
    view: &claudectl::central::ServerView,
    remote: &[FetchedUsage],
    now: i64,
) -> serde_json::Value {
    use claudectl::central::ServerView;
    let (state, error) = match view {
        ServerView::NotConnected => ("not_connected", None),
        ServerView::Unreachable {
            error, rejected, ..
        } => (
            if *rejected { "rejected" } else { "unreachable" },
            Some(error.clone()),
        ),
        ServerView::Rows(_) => ("connected", None),
    };
    let available = |alias: &str| match view {
        ServerView::Rows(rows) => rows
            .iter()
            .find(|r| r.alias.eq_ignore_ascii_case(alias))
            .is_some_and(|r| r.available),
        _ => false,
    };
    let mut accounts = status_json(remote, now)["accounts"].take();
    for account in accounts.as_array_mut().into_iter().flatten() {
        let alias = account["alias"].as_str().unwrap_or_default().to_string();
        account["available"] = available(&alias).into();
    }
    serde_json::json!({ "state": state, "error": error, "accounts": accounts })
}

/// Version of the `status --json` shape.
pub const STATUS_JSON_VERSION: u32 = 1;

/// How an account is paid for. Only `rate_limited` accounts are ever picked
/// automatically: `usage_based` has extra usage on, so running past a plan
/// window bills credits, and `unknown` cannot be proven safe. Missing or null
/// extra-usage data is not proof that extra usage is off.
pub fn billing_class(usage: Option<&UsageResponse>, plan: Option<&str>) -> &'static str {
    let Some(usage) = usage else {
        return "unknown";
    };
    match usage
        .extra_usage
        .as_ref()
        .and_then(|extra| extra.is_enabled)
    {
        Some(true) => "usage_based",
        Some(false)
            if plan.is_some_and(|plan| !plan.trim().is_empty())
                && (usage.five_hour.is_some() || usage.seven_day.is_some()) =>
        {
            "rate_limited"
        }
        _ => "unknown",
    }
}

/// Whether any window, including the model-scoped Opus, Sonnet and Fable
/// limits, is used up.
pub fn exhausted(usage: &UsageResponse) -> bool {
    let windows = [
        &usage.five_hour,
        &usage.seven_day,
        &usage.seven_day_opus,
        &usage.seven_day_sonnet,
    ];
    windows
        .into_iter()
        .flatten()
        .filter_map(|window| window.utilization)
        .chain(usage.fable_weekly().and_then(|limit| limit.percent))
        .any(|used| used >= 100.0)
}

fn window_json(window: Option<&api::UsageWindow>) -> serde_json::Value {
    match window {
        Some(window) => serde_json::json!({
            "used_percent": window.utilization,
            "resets_at": window.resets_at,
        }),
        None => serde_json::Value::Null,
    }
}

/// The `status --json` document: `{version, accounts: [...]}`, sorted by alias.
/// `{"kind": "ready" | "low" | "limit" | "unknown", "window": <name or null>}`.
fn state_json(c: &claudectl::accounts::Candidate) -> serde_json::Value {
    use claudectl::accounts::State;
    let (kind, window) = match claudectl::accounts::state(&c.windows) {
        State::Ready => ("ready", None),
        State::Low { window } => ("low", Some(window)),
        State::Limit { window, .. } => ("limit", Some(window)),
        State::Unknown => ("unknown", None),
    };
    serde_json::json!({ "kind": kind, "window": window })
}
/// The whole `status --json` document: local accounts, the server section, and the account
/// to use. Version 1; keys are only ever added (`status_json_version_1_keeps_every_key_and_type`).
fn report_json(
    local: &[FetchedUsage],
    view: &claudectl::central::ServerView,
    remote: &[FetchedUsage],
    now: i64,
    focused: bool,
) -> serde_json::Value {
    let mut report = status_json(local, now);
    report["server"] = server_json(view, remote, now);
    // The account to use and the next command, as the compact view shows them. `best` may be
    // a local profile (`next` then says `claudectl use`); `claudectl run` picks only among
    // accounts with `on_server: true`.
    let both: Vec<&FetchedUsage> = local
        .iter()
        .filter(|f| {
            !(f.on_server
                && remote
                    .iter()
                    .any(|r| r.alias.eq_ignore_ascii_case(&f.alias)))
        })
        .chain(remote)
        .collect();
    let candidates: Vec<_> = both.iter().map(|f| candidate_of(f, now)).collect();
    report["best"] = claudectl::accounts::best(&candidates)
        .map(|i| both[i].alias.clone())
        .into();
    let compact = compact(&both, now, focused);
    report["next"] = compact
        .lines()
        .last()
        .and_then(|l| l.strip_prefix("Next: "))
        .unwrap_or_default()
        .into();
    report
}
pub fn status_json(fetched: &[FetchedUsage], now: i64) -> serde_json::Value {
    let mut fetched: Vec<&FetchedUsage> = fetched.iter().collect();
    fetched.sort_by(|a, b| a.alias.cmp(&b.alias));
    let accounts: Vec<serde_json::Value> = fetched
        .into_iter()
        .map(|f| {
            let usage = f.usage.as_ref();
            let mut account = serde_json::json!({
                "alias": f.alias,
                "label": f.label,
                "active": f.is_active,
                "plan": f.plan,
                "pace_points": pace_points(f, now),
                "billing_class": billing_class(usage, f.plan.as_deref()),
                "exhausted": usage.map(exhausted),
                "windows": {
                    "five_hour": window_json(usage.and_then(|u| u.five_hour.as_ref())),
                    "seven_day": window_json(usage.and_then(|u| u.seven_day.as_ref())),
                    "seven_day_opus": window_json(usage.and_then(|u| u.seven_day_opus.as_ref())),
                    "seven_day_sonnet": window_json(usage.and_then(|u| u.seven_day_sonnet.as_ref())),
                    "fable_weekly": usage
                        .and_then(|u| u.fable_weekly())
                        .map(|limit| serde_json::json!({ "used_percent": limit.percent })),
                },
                "extra_usage": usage.and_then(|u| u.extra_usage.as_ref()).map(|extra| {
                    serde_json::json!({
                        "enabled": extra.is_enabled,
                        "used_credits": extra.used_credits,
                    })
                }),
                // `token_expiry_secs` is the absolute expiry (Unix seconds).
                "token_expires_in_seconds": f
                    .token_expiry_secs
                    .map(|expires_at| expires_at.saturating_sub(now).max(0)),
                "usage_age_seconds": f.snapshot.fetched_at.map(|at| now.saturating_sub(at).max(0)),
                "usage_stale": !f.snapshot.is_fresh_at(now),
                "error": f.error,
                // Added in SAW-12696: the shared account model's view of this account.
                "state": state_json(&candidate_of(f, now)),
                "billed": candidate_of(f, now).billed,
                "fresh": candidate_of(f, now).fresh,
                "on_server": f.on_server,
            });
            let offers = usage
                .and_then(|usage| usage.cedar_ember.as_ref())
                .map(|offers| offers.active(now))
                .unwrap_or_default();
            // Keep the offer block stable for scripts, including empty or unavailable data.
            account["limit_reset_offers"] = serde_json::json!(offers);
            account
        })
        .collect();
    serde_json::json!({ "version": STATUS_JSON_VERSION, "accounts": accounts })
}

/// Explicit switching stays local: show only this account's cached data.
pub fn run_focused(store: &AuthStore, paths: &config::Paths, alias: &str) -> Result<()> {
    let fetched = fetch_usages_from(store, paths, Some(alias), FetchMode::Cached)?;
    record_statusline_for(paths, &fetched, alias);
    print_focused(&fetched, alias);
    Ok(())
}

/// Reuse the selection snapshot after switching; never issue a second batch.
pub fn print_focused(fetched: &[FetchedUsage], alias: &str) {
    let accounts: Vec<_> = fetched
        .iter()
        .filter(|f| f.alias == alias)
        .map(|f| {
            let mut account = to_account_status(f);
            account.is_active = true;
            account
        })
        .collect();
    print_summary(&accounts);
}

/// One saved profile's usage.
pub fn fetch_alias(alias: &str, mode: FetchMode) -> Result<Option<FetchedUsage>> {
    Ok(fetch_usages(Some(alias), mode)?.into_iter().next())
}

pub fn fetch_all_usages() -> Result<Vec<FetchedUsage>> {
    fetch_usages(None, FetchMode::Normal)
}

pub fn fetch_usages_for_resets() -> Result<Vec<FetchedUsage>> {
    fetch_usages(None, FetchMode::Refresh)
}

/// The local or server account `name` names (`claudectl::accounts::resolve`). With no
/// account known at all, the name stays as typed and the lookup reports it.
pub(super) fn resolve_name(paths: &config::Paths, name: &str, cached: bool) -> Result<String> {
    let local = profile::list_profiles_from(paths)?
        .into_iter()
        .map(|p| p.meta.alias)
        .collect();
    let names = claudectl::accounts::combined_aliases(
        local,
        claudectl::central::server_aliases(paths, cached),
    );
    if names.is_empty() {
        return Ok(name.to_owned());
    }
    Ok(claudectl::accounts::resolve(name, &names)?.to_owned())
}

fn fetch_usages(alias: Option<&str>, mode: FetchMode) -> Result<Vec<FetchedUsage>> {
    let paths = config::default_paths()?;
    let store = AuthStore::real(paths.clone());
    let fetched = fetch_usages_from(&store, &paths, alias, mode)?;
    record_statusline(&paths, &fetched, alias.is_none());
    Ok(fetched)
}

/// Keep the statusline sample in step with the active account's latest
/// usage. A failure only affects the statusline, so it is a warning.
fn record_statusline(paths: &config::Paths, fetched: &[FetchedUsage], all_profiles: bool) {
    let active = fetched.iter().find(|f| f.is_active);
    // A check of one other profile says nothing about the active one.
    if active.is_none() && !all_profiles {
        return;
    }
    record_statusline_entry(paths, active);
}

/// After a switch to `alias`, record its usage as the active account's.
pub fn record_statusline_for(paths: &config::Paths, fetched: &[FetchedUsage], alias: &str) {
    record_statusline_entry(paths, fetched.iter().find(|f| f.alias == alias));
}

fn record_statusline_entry(paths: &config::Paths, entry: Option<&FetchedUsage>) {
    let now = chrono::Utc::now().timestamp();
    let active = entry.map(|f| claudectl::statusline::Active {
        alias: &f.alias,
        account_uuid: f.identity.as_ref().map(|id| id.account_uuid.as_str()),
        usage: f
            .usage
            .as_ref()
            .filter(|_| f.error.is_none() && f.snapshot.is_fresh_at(now)),
    });
    let workspace = entry.and_then(|f| f.identity.as_ref()?.organization_uuid.as_deref());
    if let Err(error) = claudectl::statusline::record_for_workspace(paths, active, workspace, now) {
        eprintln!("warning: statusline sample not updated: {error:#}");
    }
}

fn fetch_usages_from(
    store: &AuthStore,
    paths: &config::Paths,
    alias: Option<&str>,
    mode: FetchMode,
) -> Result<Vec<FetchedUsage>> {
    fetch_usages_with_refresh(store, paths, alias, mode, api::refresh_credentials_async)
}

fn fetch_usages_with_refresh(
    store: &AuthStore,
    paths: &config::Paths,
    alias: Option<&str>,
    mode: FetchMode,
    mut refresh: impl AsyncFnMut(&reqwest::Client, &api::OauthCreds) -> Result<api::OauthCreds>,
) -> Result<Vec<FetchedUsage>> {
    let profiles = match alias {
        Some(alias) => vec![profile::get_profile_from(
            paths,
            profile::validate_alias(alias)?,
        )?],
        None => profile::list_profiles_from(paths)?,
    };
    if profiles.is_empty() {
        return Ok(vec![]);
    }
    let mut cache = UsageCache::open(&paths.claudectl_dir())?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()?;
        let mut fetched = Vec::new();
        let mut refreshes = std::collections::HashMap::<String, Result<api::OauthCreds>>::new();
        for listed in profiles {
            // Switching and saved-profile mutations use this same lock. Read
            // ownership and credentials only after acquiring it, and retain it
            // through refresh and persistence. Usage GETs do not hold it.
            let auth_lock = store.lock_auth_state()?;
            let Ok(profile) = profile::get_profile_from(paths, profile::validate_alias(&listed.meta.alias)?) else {
                fetched.push(FetchedUsage {
                    alias: listed.meta.alias,
                    error: Some("saved profile disappeared or could not be read; run claudectl status again".into()),
                    ..FetchedUsage::default()
                });
                continue;
            };
            let active = profile::get_active_from(paths)?;
            // A migrated account runs from the server. The live login may still hold its
            // retired grant until the user logs out: read no live or saved credential for it.
            // A fence without a receipt may already be admitted (a lost reply): treat its
            // grant as retired too.
            let migrated = claudectl::central::is_migrated(paths, &profile.meta.alias);
            if migrated || claudectl::central::is_fenced(paths, &profile.meta.alias) {
                fetched.push(FetchedUsage {
                    alias: profile.meta.alias.clone(),
                    label: profile.meta.label.clone(),
                    is_active: active.as_deref() == Some(profile.meta.alias.as_str()),
                    error: Some(if migrated { MIGRATED } else { PENDING }.into()),
                    on_server: migrated,
                    ..FetchedUsage::default()
                });
                continue;
            }
            let refresh_owner = store.read_refresh_owner();
            let refresh_owner_known = refresh_owner.is_ok();
            let live_creds = match refresh_owner {
                Ok(creds) => creds,
                // A fallback remains usable for display, never for refresh authority.
                Err(_) => store.read_credentials().ok(),
            };
            let live_grant_key = live_creds.as_ref().and_then(|creds| {
                creds.claude_ai_oauth.refresh_token.as_deref().map(UsageCache::key)
            });
            let is_active = active.as_deref() == Some(profile.meta.alias.as_str());
            let mut result = FetchedUsage {
                alias: profile.meta.alias.clone(),
                label: profile.meta.label.clone(),
                identity: profile.meta.identity(),
                is_active,
                ..FetchedUsage::default()
            };
            if is_active {
                let live_account = profile.live_account(store).ok().flatten();
                let matches = live_creds.as_ref().is_some_and(|creds| {
                    (refresh_owner_known || profile.shares_credentials(creds))
                        && profile.matches_login(live_account.as_ref(), creds).unwrap_or(false)
                });
                result.identity = live_account.as_ref().and_then(profile::ProfileIdentity::from_oauth_account);
                if !matches {
                    result.identity = None;
                    result.error = Some(if refresh_owner_known && live_creds.is_some() {
                        ACTIVE_LOGIN_UNVERIFIED.into()
                    } else {
                        "live refresh ownership unknown; check Claude Code login or Keychain access".into()
                    });
                    fetched.push(result);
                    continue;
                }
            }
            let creds = if is_active {
                live_creds
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("live credentials unavailable"))
            } else {
                profile.read_credentials()
            };
            let mut creds = match creds {
                Ok(creds) => creds,
                Err(_) => {
                    result.error = Some("credentials unavailable or invalid".into());
                    fetched.push(result);
                    continue;
                }
            };
            result.token_expiry_secs = creds.claude_ai_oauth.expiry_secs();
            result.plan = creds
                .claude_ai_oauth
                .subscription_type
                .as_deref()
                .map(str::trim)
                .filter(|plan| !plan.is_empty())
                .map(str::to_string);
            if creds.claude_ai_oauth.access_token.trim().is_empty() {
                result.error = Some("missing access token; log in again".into());
                fetched.push(result);
                continue;
            }
            let now = chrono::Utc::now().timestamp();
            let mut profile_save_error = None;
            let grant_key = creds
                .claude_ai_oauth
                .refresh_token
                .as_deref()
                .map(UsageCache::key);
            // A saved alias can hold the same grant as the live login. Its name
            // does not transfer refresh ownership away from Claude Code.
            if creds.claude_ai_oauth.is_expired()
                && (!refresh_owner_known || is_active || (grant_key.is_some() && grant_key == live_grant_key))
            {
                result.snapshot = cache
                    .get(
                        &client,
                        &creds.claude_ai_oauth.access_token,
                        FetchMode::Cached,
                        now,
                    )
                    .await?;
                result.usage = result.snapshot.usage.clone();
                // No request was sent. Report the current refresh blocker before
                // any historical fetch error retained in the usage cache.
                result.error = if !result.snapshot.is_fresh_at(now) {
                    Some(if refresh_owner_known {
                        "expired token belongs to live login; let Claude Code refresh it".into()
                    } else {
                        "live refresh ownership unknown; check Claude Code login or Keychain access".into()
                    })
                } else {
                    result.snapshot.error.clone()
                };
                fetched.push(result);
                continue;
            }
            if creds.claude_ai_oauth.is_expired()
                && let Some(grant) = creds.claude_ai_oauth.refresh_token.as_deref()
                && let Some(snapshot) = cache.refresh_cooldown(&creds.claude_ai_oauth.access_token, grant, now)
            {
                result.usage = snapshot.usage.clone();
                result.error = snapshot.error.clone();
                result.snapshot = snapshot;
                fetched.push(result);
                continue;
            }
            // Claude Code owns refresh for the active profile. Cached and cooldown
            // paths do not contact either the usage endpoint or the token endpoint.
            if !is_active
                && creds.claude_ai_oauth.is_expired()
                && creds.claude_ai_oauth.refresh_token.is_some()
                && (grant_key
                    .as_ref()
                    .is_some_and(|key| refreshes.contains_key(key))
                    || cache.should_request(&creds.claude_ai_oauth.access_token, mode, now))
            {
                let key_for_grant = creds.claude_ai_oauth.refresh_token.clone().expect("refresh token checked above");
                let key = grant_key.expect("refresh token checked above");
                let refreshed = match refreshes.entry(key.clone()) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(refresh(&client, &creds.claude_ai_oauth).await)
                    }
                };
                match refreshed {
                    Ok(rotated) => {
                        creds.claude_ai_oauth = rotated.clone();
                        if let Err(error) = profile::persist_rotated_grant(paths, active.as_deref(), &profile, &creds, &key) {
                            profile_save_error = Some(format!(
                                "token refreshed but saving profiles failed; affected aliases may need login ({error})"
                            ));
                        }
                        cache.refresh_succeeded(&key_for_grant)?;
                        result.token_expiry_secs = creds.claude_ai_oauth.expiry_secs();
                    }
                    Err(error) => {
                        result.snapshot = cache.refresh_failed_for_grant(
                            &creds.claude_ai_oauth.access_token,
                            creds.claude_ai_oauth.refresh_token.as_deref().expect("refresh token checked"),
                            error,
                            chrono::Utc::now().timestamp(),
                        )?;
                        result.usage = result.snapshot.usage.clone();
                        result.error = result.snapshot.error.clone();
                        fetched.push(result);
                        continue;
                    }
                }
            }
            drop(auth_lock);
            result.snapshot = cache
                .get(
                    &client,
                    &creds.claude_ai_oauth.access_token,
                    mode,
                    chrono::Utc::now().timestamp(),
                )
                .await?;
            result.usage = result.snapshot.usage.clone();
            result.error = profile_save_error.or_else(|| result.snapshot.error.clone());
            if result.usage.is_none() && result.error.is_none() {
                result.error = Some("no cached data; run claudectl status".into());
            }
            fetched.push(result);
        }
        Ok(fetched)
    })
}

fn to_account_status(f: &FetchedUsage) -> AccountStatus {
    match (&f.usage, &f.error) {
        (Some(usage), _) => AccountStatus {
            alias: f.alias.clone(),
            label: f.label.clone(),
            snapshot: f.snapshot.clone(),
            h5_pct: usage.five_hour.as_ref().and_then(|w| w.utilization),
            d7_pct: usage.seven_day.as_ref().and_then(|w| w.utilization),
            h5_reset: format_window_reset(usage.five_hour.as_ref()),
            d7_reset: format_window_reset(usage.seven_day.as_ref()),
            opus_pct: usage.seven_day_opus.as_ref().and_then(|w| w.utilization),
            sonnet_pct: usage.seven_day_sonnet.as_ref().and_then(|w| w.utilization),
            fable_pct: usage.fable_weekly().and_then(|l| l.percent),
            has_fable_limit: usage.fable_weekly().is_some(),
            token_expiry_secs: f.token_expiry_secs,
            is_active: f.is_active,
            is_error: f.error.is_some() || !f.snapshot.is_fresh_at(chrono::Utc::now().timestamp()),
            error_msg: f.error.clone().unwrap_or_default(),
            on_server: f.on_server,
        },
        (None, err) => AccountStatus {
            alias: f.alias.clone(),
            label: f.label.clone(),
            snapshot: f.snapshot.clone(),
            h5_pct: None,
            d7_pct: None,
            h5_reset: "-".to_string(),
            d7_reset: "-".to_string(),
            opus_pct: None,
            sonnet_pct: None,
            fable_pct: None,
            has_fable_limit: false,
            token_expiry_secs: f.token_expiry_secs,
            is_active: f.is_active,
            is_error: true,
            error_msg: err.clone().unwrap_or_else(|| "error".to_string()),
            on_server: f.on_server,
        },
    }
}

fn fetched_at() -> String {
    let local = chrono::Local::now();
    format!("Usage checked at {}\n\n", local.format("%a %b %d %H:%M:%S"))
}

/// The `status --details` table and its two notes. Its columns and cells are a contract:
/// autoreview and fleet scripts parse it (`status_details_table_keeps_its_columns_and_cells`).
fn details_table(accounts: &[AccountStatus]) -> String {
    let show_models = accounts
        .iter()
        .any(|a| a.opus_pct.is_some() || a.sonnet_pct.is_some());
    let show_fable = show_fable_column(accounts);

    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        table.force_no_tty();
    }
    let show_label = show_label_column(accounts);
    let mut header = vec!["Account", "5h", "5h Reset", "7d", "7d Reset"];
    if show_label {
        header.insert(1, "Label");
    }
    if show_models {
        header.push("Opus 7d");
        header.push("Sonnet 7d");
    }
    if show_fable {
        header.push("Fable 7d");
    }
    header.push("Token expiry");
    header.extend(["Account capacity", "Data age", "Next fetch", "Usage fetch"]);
    table.set_header(header);

    for account in accounts {
        table.add_row(with_label(
            render_row(account, show_models, show_fable),
            account,
            show_label,
        ));
    }
    format!(
        "{table}\nPercentages are used capacity. Fetch success does not prove model access.\nCached data can lag by 5m. HTTP 429 limits usage checks, not proof of exhausted capacity.\n"
    )
}

/// Describe the next action without treating expired tokens or API throttling
/// as proof that an account needs login or has exhausted its allowance.
fn next_step(s: &AccountStatus) -> (String, String) {
    let error = s.error_msg.as_str();
    let run = || {
        if s.alias.starts_with('-') {
            return claudectl::shell::run_command(&s.alias);
        }
        format!(
            "claudectl server run {}",
            claudectl::shell::quote_arg(&s.alias)
        )
    };
    if error == MIGRATED {
        return ("On server".into(), run());
    }
    if error == PENDING {
        return (
            "Migration pending".into(),
            format!(
                "claudectl server migrate --all --exclusive-owner (or --abort {})",
                claudectl::shell::quote_arg(&s.alias)
            ),
        );
    }
    if error == NOT_ON_SERVER {
        return (
            "Not on server".into(),
            format!(
                "claudectl server login {}",
                claudectl::shell::quote_arg(&s.alias)
            ),
        );
    }
    if s.on_server {
        let status = || {
            format!(
                "claudectl server status {}",
                claudectl::shell::quote_arg(&s.alias)
            )
        };
        if error.starts_with(REFUSED) {
            return (
                "Server refused".into(),
                "Check claudectl server devices; reconnect with claudectl server connect".into(),
            );
        }
        if error.starts_with(UNREACHABLE) {
            return (
                "Server unreachable".into(),
                "Check the server connection; run claudectl status again".into(),
            );
        }
        if error.contains("login_required") {
            return (
                "Login needed".into(),
                format!(
                    "claudectl server renew {}",
                    claudectl::shell::quote_arg(&s.alias)
                ),
            );
        }
        if error.contains("account_unverified") {
            return ("Verification pending".into(), status());
        }
        if error.contains("no saved usage") {
            return ("Usage unknown".into(), "Run claudectl status".into());
        }
        if !error.is_empty() {
            return ("Unavailable".into(), status());
        }
        let (label, action) = local_step(s);
        let action = if label.ends_with("limit reached") {
            action
        } else {
            run()
        };
        return (label, action);
    }
    local_step(s)
}

const ACTIVE_LOGIN_UNVERIFIED: &str = "Cannot confirm the active workspace. To keep the current Claude Code login, run claudectl save <distinct-alias>.";

fn local_step(s: &AccountStatus) -> (String, String) {
    let error = s.error_msg.as_str();
    if error == ACTIVE_LOGIN_UNVERIFIED {
        return (
            "Check live workspace".into(),
            "claudectl save <distinct-alias>".into(),
        );
    }
    if error.contains("ownership unknown") {
        return (
            "Check live login".into(),
            "Check Keychain access and Claude Code login".into(),
        );
    }
    if error.contains("belongs to live login") {
        return (
            "Let Claude refresh".into(),
            "Open Claude Code; login only if refresh fails".into(),
        );
    }
    if error.contains("missing access token") || error.contains("authentication rejected") {
        let action = if s.is_active {
            "Open Claude Code and run /login".into()
        } else {
            format!("claudectl login {}", claudectl::shell::quote_arg(&s.alias))
        };
        return ("Login needed".into(), action);
    }
    if error.contains("saving profiles failed") {
        return (
            "Profile save failed".into(),
            "Check file permissions; log in again if needed".into(),
        );
    }
    if error.contains("HTTP 429") {
        let label = if error.contains("token refresh") {
            "Refresh throttled"
        } else {
            "Usage check throttled"
        };
        return (label.into(), retry_step(s));
    }
    if error.contains("HTTP 403") {
        return (
            "Access denied".into(),
            "Check account permissions in Claude Code".into(),
        );
    }
    if error.contains("credentials unavailable") {
        return if s.is_active {
            (
                "Cannot read login".into(),
                "Check Claude Code login and Keychain access".into(),
            )
        } else {
            (
                "Cannot read saved login".into(),
                "Check saved file permissions; re-save or log in".into(),
            )
        };
    }
    if !error.is_empty() && !error.contains("no cached data") {
        return (
            "Check failed".into(),
            format!("{}; see --details", retry_step(s)),
        );
    }
    if s.is_error || !s.snapshot.is_fresh_at(chrono::Utc::now().timestamp()) {
        return ("Usage unknown".into(), retry_step(s));
    }
    if s.d7_pct.is_some_and(|pct| pct >= 100.0) {
        return ("Weekly limit reached".into(), reset_step(&s.d7_reset));
    }
    if s.h5_pct.is_some_and(|pct| pct >= 100.0) {
        return ("5-hour limit reached".into(), reset_step(&s.h5_reset));
    }
    let limited = capacity(s);
    if limited.ends_with("limit reached") {
        return (limited, "Use another account: claudectl run".into());
    }
    if s.h5_pct.is_none() || s.d7_pct.is_none() {
        return (
            "Usage unknown".into(),
            "Check model access in Claude Code".into(),
        );
    }
    (
        "Within usage limits".into(),
        "No action needed for reported usage".into(),
    )
}

fn retry_step(s: &AccountStatus) -> String {
    let now = chrono::Utc::now().timestamp();
    match s.snapshot.next_fetch_at {
        Some(at) if at > now => format!("Run status in {}", short_duration(at - now)),
        _ => "Run claudectl status again".into(),
    }
}

fn short_duration(seconds: i64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format_duration(seconds)
    }
}

fn reset_step(reset: &str) -> String {
    match reset.split(" (").next().unwrap_or(reset) {
        "-" => "Wait for reset or use another account".into(),
        "now" => "Run status again to check reset".into(),
        relative => format!("Resets {relative}; or use another account"),
    }
}

/// Where the account lives and whether it is in use.
fn state(s: &AccountStatus) -> &'static str {
    if s.error_msg == PENDING {
        "migrating"
    } else if s.on_server {
        if s.error_msg.is_empty() || s.error_msg == MIGRATED {
            "on server"
        } else {
            "unavailable"
        }
    } else if s.is_active {
        "active"
    } else {
        "local"
    }
}

fn summary_row(s: &AccountStatus) -> Vec<Cell> {
    let (status, action) = next_step(s);
    let alias = if s.is_active {
        format!("* {}", s.alias)
    } else {
        s.alias.clone()
    };
    let now = chrono::Utc::now().timestamp();
    let usage = if !s.is_error && s.snapshot.is_fresh_at(now) {
        [
            ("5h", s.h5_pct),
            ("week", s.d7_pct),
            ("Fable", s.fable_pct),
            ("Opus", s.opus_pct),
            ("Sonnet", s.sonnet_pct),
        ]
        .into_iter()
        .filter_map(|(name, pct)| pct.map(|p| format!("{name}: {}", usage_percent(p))))
        .collect::<Vec<_>>()
        .join("\n")
    } else {
        "Unknown".into()
    };
    let data = if s.snapshot.is_fresh_at(now) && !s.is_error {
        if s.snapshot.source == "server" {
            "Account server".into()
        } else if s.snapshot.source == "live" {
            "Live".into()
        } else {
            "Recent cache".into()
        }
    } else if s.snapshot.is_fresh_at(now) {
        "Recent; check failed".into()
    } else if let Some(at) = s.snapshot.fetched_at {
        format!("Old: {} ago", short_duration(now.saturating_sub(at).max(0)))
    } else {
        "No data".into()
    };
    let status_color = if status == "Within usage limits" {
        Color::Green
    } else if status.ends_with("limit reached")
        || matches!(
            status.as_str(),
            "Login needed" | "Access denied" | "Profile save failed"
        )
    {
        Color::Red
    } else {
        Color::Yellow
    };
    // One color for the usage group: the most-used reported window wins.
    let usage_color = if s.is_error || !s.snapshot.is_fresh_at(now) {
        Color::Yellow
    } else {
        usage_color(
            [s.h5_pct, s.d7_pct, s.fable_pct, s.opus_pct, s.sonnet_pct]
                .into_iter()
                .flatten()
                .reduce(f64::max)
                .unwrap_or(0.0),
        )
    };
    let alias = if s.is_active {
        Cell::new(alias)
            .fg(Color::Cyan)
            .add_attribute(Attribute::Bold)
    } else {
        Cell::new(alias)
    };
    let state = state(s);
    let state = if state == "unavailable" {
        Cell::new(state).fg(Color::Yellow)
    } else {
        Cell::new(state)
    };
    vec![
        alias,
        state,
        Cell::new(status)
            .fg(status_color)
            .add_attribute(Attribute::Bold),
        Cell::new(usage).fg(usage_color),
        Cell::new(data).add_attribute(Attribute::Dim),
        Cell::new(action),
    ]
}

fn display_plan(f: &FetchedUsage) -> String {
    f.plan
        .as_deref()
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
        .map(|plan| match plan.trim().to_ascii_lowercase().as_str() {
            "pro" => "Pro".into(),
            "max" => "Max".into(),
            "team" => "Team".into(),
            "enterprise" => "Enterprise".into(),
            _ => plan.trim().to_owned(),
        })
        .unwrap_or_else(|| "-".into())
}

/// Percentage points above the straight-line weekly budget, as in codexctl status.
fn pace_points(f: &FetchedUsage, now: i64) -> Option<f64> {
    if f.error.is_some() || !f.snapshot.is_fresh_at(now) {
        return None;
    }
    let window = f.usage.as_ref()?.seven_day.as_ref()?;
    let used = window.utilization?;
    let remaining = window.reset_timestamp()?.checked_sub(now)?;
    if !(0..=604800).contains(&remaining) || !used.is_finite() || !(0.0..=100.0).contains(&used) {
        return None;
    }
    Some(used - (1.0 - remaining as f64 / 604800.0) * 100.0)
}

fn display_pace(points: Option<f64>) -> String {
    match points.map(f64::round) {
        Some(points) if points > 0.0 => format!("+{points:.0} ahead"),
        Some(points) if points < 0.0 => format!("{points:.0} behind"),
        Some(_) => "0 on pace".into(),
        None => "-".into(),
    }
}

fn offer_count(f: &FetchedUsage, now: i64) -> String {
    let offers = f.usage.as_ref().and_then(|usage| {
        usage.cedar_ember.as_ref().map(|offers| {
            let mut exhausted = claudectl::limit_resets::exhausted_windows(usage);
            for window in offers.provider_exhausted() {
                if !exhausted.contains(&window) {
                    exhausted.push(window);
                }
            }
            offers.usable_count(&exhausted, now)
        })
    });
    match offers {
        Some(count) => count.to_string(),
        None if f.on_server => "0".into(),
        None => "-".into(),
    }
}

fn summary_table(accounts: &[AccountStatus], no_color: bool) -> Table {
    let mut table = Table::new();
    table.load_preset(UTF8_FULL);
    table.style_text_only();
    table.apply_modifier(UTF8_ROUND_CORNERS);
    if no_color {
        table.force_no_tty();
    }
    let show_label = show_label_column(accounts);
    let mut header = vec![
        "Account",
        "State",
        "Status",
        "Usage used",
        "Data",
        "Next step",
    ];
    if show_label {
        header.insert(1, "Label");
    }
    table.set_header(header.into_iter().map(|label| {
        Cell::new(label)
            .fg(Color::Cyan)
            .add_attribute(Attribute::Bold)
    }));
    for account in accounts {
        table.add_row(with_label(summary_row(account), account, show_label));
    }
    table
}

/// The Label column appears only when some account has a label.
fn show_label_column(accounts: &[AccountStatus]) -> bool {
    accounts.iter().any(|a| a.label.is_some())
}

/// Insert the Label cell after the Account cell.
fn with_label(mut row: Vec<Cell>, account: &AccountStatus, show_label: bool) -> Vec<Cell> {
    if show_label {
        row.insert(1, Cell::new(account.label.as_deref().unwrap_or("")));
    }
    row
}

/// An account as the shared picker (`claudectl::accounts`) sees it. A local profile is
/// never billed only when it is `rate_limited`; a server account only when extra usage is
/// known off.
pub(super) fn candidate_of(f: &FetchedUsage, now: i64) -> claudectl::accounts::Candidate {
    claudectl::accounts::Candidate {
        name: f.alias.clone(),
        windows: f
            .usage
            .as_ref()
            .map(claudectl::accounts::windows)
            .unwrap_or_default(),
        fresh: f.error.is_none() && f.usage.is_some() && f.snapshot.is_fresh_at(now),
        billed: if f.on_server {
            f.usage
                .as_ref()
                .and_then(|u| u.extra_usage.as_ref())
                .and_then(|e| e.is_enabled)
                != Some(false)
        } else {
            billing_class(f.usage.as_ref(), f.plan.as_deref()) != "rate_limited"
        },
    }
}

fn limit_reset_notes(fetched: &[&FetchedUsage], now: i64) -> String {
    let mut notes = String::new();
    for account in fetched {
        let offers = account
            .usage
            .as_ref()
            .and_then(|usage| usage.cedar_ember.as_ref())
            .map(|offers| offers.active(now))
            .unwrap_or_default();
        if offers.is_empty() {
            continue;
        }
        let old = if account.snapshot.is_fresh_at(now) {
            ""
        } else {
            " (old data)"
        };
        notes.push_str(&format!("Limit resets for {}{old}:\n", account.alias));
        for offer in offers {
            notes.push_str(&format!("  {}\n", offer.summary(now)));
        }
        notes.push_str(&format!("  {}\n", claudectl::limit_resets::HINT));
    }
    notes
}

/// One line per account and one final `Next:` recommendation, with optional reset notes.
fn compact(fetched: &[&FetchedUsage], now: i64, focused: bool) -> String {
    use claudectl::accounts::{self, State};
    if fetched.is_empty() {
        return "No accounts yet.\n\nNext: claudectl server connect <server-url> --name <machine>, then claudectl add <name>\n".into();
    }
    let candidates: Vec<_> = fetched.iter().map(|f| candidate_of(f, now)).collect();
    let best = accounts::best(&candidates);
    let names = if focused {
        fetched.iter().map(|f| f.alias.clone()).collect()
    } else {
        accounts::short_names(&fetched.iter().map(|f| f.alias.as_str()).collect::<Vec<_>>())
    };
    let show_fable = candidates
        .iter()
        .any(|c| c.windows.iter().any(|w| w.name == "Fable"));
    let pct = |c: &accounts::Candidate, name: &str| {
        c.windows
            .iter()
            .find(|w| w.name == name)
            .and_then(|w| w.used)
            .map_or_else(|| "-".to_string(), |p| format!("{p:.0}%"))
    };
    let reset_of = |c: &accounts::Candidate, name: &str| {
        c.windows
            .iter()
            .find(|w| w.name == name)
            .and_then(|w| w.resets_at)
            .map(|at| format!("{name} {}", claudectl::accounts::until(at, now)))
    };
    // Usable accounts first (best first), then low, limits, and unknown.
    let rank = |i: usize| {
        let c = &candidates[i];
        let state = accounts::state(&c.windows);
        let order = match (Some(i) == best, &state, c.fresh) {
            (true, ..) => 0,
            (_, State::Ready, true) => 1,
            (_, State::Low { .. }, true) => 2,
            (_, State::Limit { .. }, _) => 4,
            _ => 3,
        };
        let highest = c
            .windows
            .iter()
            .filter_map(|w| w.used)
            .fold(0.0_f64, f64::max);
        (order, (highest * 100.0) as i64, names[i].clone())
    };
    let mut order: Vec<usize> = (0..fetched.len()).collect();
    order.sort_by_key(|&i| rank(i));
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut header = vec!["Account", "Plan", "5h", "Week"];
    let show_pace = fetched.iter().any(|f| pace_points(f, now).is_some());
    if show_pace {
        header.push("Pace");
    }
    if show_fable {
        header.push("Fable");
    }
    header.extend(["Window resets", "Offers", "State"]);
    rows.push(header.iter().map(|h| h.to_string()).collect());
    let mut markers = vec!["  ".to_string()];
    // The first error row's fix, for the Next line when no account is usable.
    let mut fix: Option<String> = None;
    for &i in &order {
        let (f, c) = (fetched[i], &candidates[i]);
        let state = accounts::state(&c.windows);
        let (resets, mut text) = match (&f.error, &state) {
            (Some(_), _) => {
                // The same label and fix as `--details` (`next_step`).
                let (label, action) = next_step(&to_account_status(f));
                if action.starts_with("claudectl ") && fix.is_none() {
                    fix = Some(action);
                }
                ("-".to_string(), label.to_lowercase())
            }
            (None, State::Limit { window, .. }) => (
                reset_of(c, window)
                    .or_else(|| reset_of(c, "week"))
                    .unwrap_or_else(|| "-".into()),
                format!("{window} limit"),
            ),
            (None, State::Low { window }) => (
                reset_of(c, window).unwrap_or_else(|| "-".into()),
                format!("low ({window})"),
            ),
            (None, State::Ready) => (
                reset_of(c, "5h").unwrap_or_else(|| "-".into()),
                "ready".into(),
            ),
            (None, State::Unknown) => ("-".into(), "no usage data".into()),
        };
        if f.error.is_none() && !c.fresh && !matches!(state, State::Unknown) {
            text.push_str(" (old data)");
        }
        if c.billed && f.error.is_none() && matches!(state, State::Ready | State::Low { .. }) {
            text.push_str(" (may bill)");
        }
        if f.is_active {
            if f.on_server {
                text.push_str(" (plain claude)");
            } else {
                text.push_str(" (local login, waiting for Claude Code to refresh)");
            }
        }
        let mut row = vec![
            names[i].clone(),
            display_plan(f),
            pct(c, "5h"),
            pct(c, "week"),
        ];
        if show_pace {
            row.push(display_pace(pace_points(f, now)));
        }
        if show_fable {
            row.push(pct(c, "Fable"));
        }
        row.extend([resets, offer_count(f, now), text]);
        rows.push(row);
        markers.push(
            if Some(i) == best {
                "→ "
            } else if f.is_active {
                "* "
            } else {
                "  "
            }
            .into(),
        );
    }
    let widths: Vec<usize> = (0..rows[0].len())
        .map(|col| {
            rows.iter()
                .map(|r| r[col].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for (marker, row) in markers.iter().zip(&rows) {
        let last = row.len() - 1;
        let line: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(col, cell)| {
                if col == last {
                    cell.clone()
                } else {
                    format!("{cell:<w$}", w = widths[col])
                }
            })
            .collect();
        out.push_str(marker);
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    }
    out.push('\n');
    out.push_str(&limit_reset_notes(fetched, now));
    let named_command = |i: usize| {
        let f = fetched[i];
        if f.on_server {
            return claudectl::shell::run_command(&f.alias);
        }
        let end_options = if f.alias.starts_with('-') { "-- " } else { "" };
        format!(
            "claudectl use {end_options}{}",
            claudectl::shell::arg(&f.alias)
        )
    };
    match best {
        Some(i) if !focused && fetched[i].on_server => {
            out.push_str(&format!("Next: claudectl run   (picks {})\n", names[i]));
        }
        Some(i) => out.push_str(&format!("Next: {}\n", named_command(i))),
        None => {
            // Room, but not provably free of billing: name one; never pick it silently.
            let unpicked = order.iter().copied().find(|&i| {
                let c = &candidates[i];
                c.fresh
                    && c.billed
                    && matches!(
                        accounts::state(&c.windows),
                        State::Ready | State::Low { .. }
                    )
            });
            match unpicked {
                Some(i) => out.push_str(&format!(
                    "Next: {}   (not picked automatically: it may bill)\n",
                    named_command(i)
                )),
                None => match fix {
                    Some(command) => out.push_str(&format!("Next: {command}\n")),
                    None => out
                        .push_str("Next: claudectl status --details   (no account can be picked automatically)\n"),
                },
            }
        }
    }
    out
}

fn print_summary(accounts: &[AccountStatus]) {
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
    let table = summary_table(accounts, no_color);
    println!("{table}");
    println!();
    println!("* Active account. Old or failed-check usage is hidden. Cache can lag by 5 minutes.");
    println!(
        "Expired tokens alone do not mean login is needed. Usage checks do not test model access."
    );
    println!("Use claudectl status --details for token expiry, old usage, and fetch errors.");
}

fn show_fable_column(accounts: &[AccountStatus]) -> bool {
    accounts.iter().any(|a| a.has_fable_limit)
}

fn render_row(s: &AccountStatus, show_models: bool, show_fable: bool) -> Vec<Cell> {
    let alias = if s.is_active {
        format!("* {}", s.alias)
    } else {
        s.alias.clone()
    };

    let mut row = vec![
        Cell::new(alias),
        colorize_usage_pct(s.h5_pct),
        Cell::new(&s.h5_reset),
        colorize_usage_pct(s.d7_pct),
        Cell::new(&s.d7_reset),
    ];
    if show_models {
        row.push(colorize_usage_pct(s.opus_pct));
        row.push(colorize_usage_pct(s.sonnet_pct));
    }
    if show_fable {
        row.push(colorize_usage_pct(s.fable_pct));
    }
    row.push(token_cell(s.token_expiry_secs));
    row.push(Cell::new(capacity(s)));
    let now = chrono::Utc::now().timestamp();
    row.push(Cell::new(
        s.snapshot
            .fetched_at
            .map(|at| {
                let age = format!("{}s", now.saturating_sub(at).max(0));
                if s.snapshot.is_fresh_at(now) {
                    age
                } else {
                    format!("{age} (stale)")
                }
            })
            .unwrap_or_else(|| "unknown".into()),
    ));
    row.push(Cell::new(
        s.snapshot
            .next_fetch_at
            .map(|at| {
                if at > now {
                    format!("in {}s", at.saturating_sub(now))
                } else {
                    "on next check".into()
                }
            })
            .unwrap_or_else(|| "-".into()),
    ));
    let fetch = if s.error_msg.is_empty() {
        s.snapshot.source.to_string()
    } else if s.snapshot.source.is_empty() {
        s.error_msg.clone()
    } else {
        format!("{}: {}", s.snapshot.source, s.error_msg)
    };
    row.push(Cell::new(fetch));
    row
}

fn capacity(s: &AccountStatus) -> String {
    if s.is_error {
        return "unknown; see last data".into();
    }
    if s.d7_pct.is_some_and(|pct| pct >= 100.0) {
        return "weekly limit reached".into();
    }
    if s.h5_pct.is_some_and(|pct| pct >= 100.0) {
        return "5h limit reached".into();
    }
    let models: Vec<_> = [
        ("Fable", s.fable_pct),
        ("Opus", s.opus_pct),
        ("Sonnet", s.sonnet_pct),
    ]
    .into_iter()
    .filter_map(|(name, pct)| pct.filter(|p| *p >= 100.0).map(|_| name))
    .collect();
    if !models.is_empty() {
        return format!("{} limit reached", models.join("/"));
    }
    if s.h5_pct.is_none() || s.d7_pct.is_none() {
        return "unknown".into();
    }
    "below reported limits".into()
}

/// Stored expiry is independent of whether the usage API accepted the request.
fn token_cell(expiry_secs: Option<i64>) -> Cell {
    match expiry_secs {
        None => Cell::new("unknown"),
        Some(exp) => {
            let diff = exp - chrono::Utc::now().timestamp();
            if diff <= 0 {
                return Cell::new("expired").fg(Color::Red);
            }
            let color = if diff >= 86400 {
                Color::Green
            } else if diff >= 3600 {
                Color::Yellow
            } else {
                Color::Red
            };
            Cell::new(format_duration(diff)).fg(color)
        }
    }
}

fn colorize_usage_pct(pct: Option<f64>) -> Cell {
    let Some(pct) = pct else {
        return Cell::new("-");
    };
    Cell::new(usage_percent(pct)).fg(usage_color(pct))
}

fn usage_percent(pct: f64) -> String {
    // Do not round a window that still has capacity up to a full limit.
    if (99.5..100.0).contains(&pct) {
        "<100%".into()
    } else {
        format!("{pct:.0}%")
    }
}

fn usage_color(pct: f64) -> Color {
    if pct >= 80.0 {
        Color::Red
    } else if pct >= 50.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn format_window_reset(window: Option<&UsageWindow>) -> String {
    let Some(reset_ts) = window.and_then(|w| w.reset_timestamp()) else {
        return "-".to_string();
    };
    let now = chrono::Utc::now().timestamp();
    let diff_secs = reset_ts - now;
    if diff_secs <= 0 {
        "now".to_string()
    } else if diff_secs >= 86400 {
        format!(
            "in {} ({})",
            short_duration(diff_secs),
            format_reset_timestamp(reset_ts)
        )
    } else {
        format!("in {}", short_duration(diff_secs))
    }
}

fn format_reset_timestamp(reset_ts: i64) -> String {
    chrono::DateTime::from_timestamp(reset_ts, 0)
        .map(|dt| {
            let local = dt.with_timezone(&chrono::Local);
            local.format("%a %b %d %H:%M").to_string()
        })
        .unwrap_or_else(|| "-".to_string())
}

fn format_duration(secs: i64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let minutes = (secs % 3600) / 60;

    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else {
        format!("{minutes}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_account(h5: Option<f64>, d7: Option<f64>, is_error: bool) -> AccountStatus {
        let mut a = account(h5, d7, is_error);
        let now = chrono::Utc::now().timestamp();
        a.snapshot.fetched_at = Some(now);
        a.snapshot.valid_until = Some(now + 300);
        a
    }

    #[test]
    fn summary_styles_active_account_capacity_and_unknown_data() {
        let mut a = fresh_account(Some(20.0), Some(30.0), false);
        a.is_active = true;
        let row = summary_row(&a);
        assert_eq!(
            row[0],
            Cell::new("* a@x")
                .fg(Color::Cyan)
                .add_attribute(Attribute::Bold)
        );
        assert_eq!(row[1].content(), "active");
        assert_eq!(
            row[2],
            Cell::new("Within usage limits")
                .fg(Color::Green)
                .add_attribute(Attribute::Bold)
        );
        assert_eq!(row[3], Cell::new("5h: 20%\nweek: 30%").fg(Color::Green));
        a.d7_pct = Some(100.0);
        assert_eq!(
            summary_row(&a)[2],
            Cell::new("Weekly limit reached")
                .fg(Color::Red)
                .add_attribute(Attribute::Bold)
        );
        assert_eq!(
            summary_row(&a)[3],
            Cell::new("5h: 20%\nweek: 100%").fg(Color::Red)
        );
        a.is_error = true;
        assert_eq!(summary_row(&a)[3], Cell::new("Unknown").fg(Color::Yellow));
    }

    #[test]
    fn summary_color_is_optional_and_plain_output_keeps_all_advice() {
        let a = fresh_account(Some(20.0), Some(30.0), false);
        let mut colored = summary_table(&[a], false);
        colored.enforce_styling();
        assert!(colored.to_string().contains("\x1b["));
        let plain =
            summary_table(&[fresh_account(Some(20.0), Some(30.0), false)], true).to_string();
        assert!(!plain.contains("\x1b["));
        assert!(plain.contains("Within usage limits"));
        assert!(plain.contains("No action needed for reported usage"));
        assert!(plain.starts_with('╭'));
    }

    #[test]
    fn nearly_full_usage_is_not_displayed_as_a_reached_limit() {
        assert_eq!(usage_percent(99.6), "<100%");
        assert_eq!(usage_percent(100.0), "100%");
        assert_eq!(usage_color(49.0), Color::Green);
        assert_eq!(usage_color(50.0), Color::Yellow);
        assert_eq!(usage_color(80.0), Color::Red);
        let a = fresh_account(Some(99.6), Some(20.0), false);
        assert_eq!(next_step(&a).0, "Within usage limits");
        assert!(summary_row(&a)[3].content().contains("5h: <100%"));
    }

    #[test]
    fn the_active_account_is_named_only_while_the_live_login_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = config::Paths::from_home(tmp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let store = AuthStore::file_only(paths.clone());
        let creds: api::CredentialsFile = serde_json::from_value(serde_json::json!({
            "claudeAiOauth": {"accessToken":"test-access", "refreshToken":"test-grant", "expiresAt":1}
        }))
        .unwrap();
        profile::save_profile_to(
            &paths,
            "work",
            &creds,
            Some(serde_json::json!({"accountUuid": "u1"})),
        )
        .unwrap();
        profile::set_active_from(&paths, "work").unwrap();
        store.write_credentials(&creds).unwrap();
        for (live, expected) in [("u2", None), ("u1", Some("u1"))] {
            std::fs::write(
                paths.claude_json(),
                serde_json::json!({"oauthAccount": {"accountUuid": live}}).to_string(),
            )
            .unwrap();
            let fetched =
                fetch_usages_with_refresh(&store, &paths, None, FetchMode::Cached, async |_, _| {
                    panic!("no refresh in this test")
                })
                .unwrap();
            assert_eq!(
                fetched[0]
                    .identity
                    .as_ref()
                    .map(|id| id.account_uuid.as_str()),
                expected,
                "live login {live}"
            );
        }
    }

    #[test]
    fn an_unverified_server_account_is_not_shown_as_a_lost_login() {
        for (error, label, action) in [
            (
                "account_unverified",
                "Verification pending",
                "claudectl server status 'work'",
            ),
            (
                "login_required",
                "Login needed",
                "claudectl server renew 'work'",
            ),
        ] {
            let mut fetched = server("work", "{}");
            fetched.error = Some(format!("account server: {error}"));
            assert_eq!(
                next_step(&to_account_status(&fetched)),
                (label.into(), action.into())
            );
        }
    }

    #[test]
    fn expired_live_token_reports_current_blocker_before_cached_throttling() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = config::Paths::from_home(tmp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let store = AuthStore::file_only(paths.clone());
        let creds: api::CredentialsFile = serde_json::from_value(serde_json::json!({
            "claudeAiOauth": {"accessToken":"test-expired-access", "refreshToken":"test-live-grant", "expiresAt":1}
        })).unwrap();
        profile::save_profile_to(&paths, "live", &creds, None).unwrap();
        profile::set_active_from(&paths, "live").unwrap();
        store.write_credentials(&creds).unwrap();
        let now = chrono::Utc::now().timestamp();
        let key = UsageCache::key("test-expired-access");
        std::fs::create_dir_all(paths.claudectl_dir().join("usage")).unwrap();
        std::fs::write(
            paths.claudectl_dir().join("usage/cache-v1.json"),
            serde_json::to_vec(&serde_json::json!({
                "entries": {key: {"usage":null,"fetched_at":now-3600,"next_attempt":now-1,
                    "failures":1,"error":"usage fetch failed (HTTP 429)"}},
                "rate_until":0,"rate_failures":0,"next_request_ms":0
            }))
            .unwrap(),
        )
        .unwrap();
        for expected in ["Let Claude refresh", "Check live login"] {
            let fetched =
                fetch_usages_with_refresh(&store, &paths, None, FetchMode::Normal, async |_, _| {
                    panic!("live-owned token must not refresh")
                })
                .unwrap();
            assert_eq!(next_step(&to_account_status(&fetched[0])).0, expected);
            profile::set_active_from(&paths, "other").unwrap();
            std::fs::write(paths.claude_credentials_file(), "invalid test data").unwrap();
        }
    }

    #[test]
    fn summary_reset_advice_uses_seconds_below_one_minute() {
        let window = UsageWindow {
            utilization: Some(100.0),
            resets_at: Some((chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc3339()),
        };
        let reset = format_window_reset(Some(&window));
        let step = reset_step(&reset);
        assert!(step.contains("s; or use another account"), "{step}");
        assert!(!step.contains("0m"), "{step}");
    }

    #[test]
    fn summary_distinguishes_recent_failed_checks_and_short_retries() {
        let now = chrono::Utc::now().timestamp();
        let mut a = account(Some(100.0), Some(100.0), true);
        a.snapshot.fresh = true;
        a.snapshot.fetched_at = Some(now - 30);
        a.snapshot.valid_until = Some(now + 270);
        a.snapshot.next_fetch_at = Some(now + 30);
        a.error_msg = "usage fetch failed (HTTP 429)".into();
        let row = summary_row(&a);
        assert_eq!(row[4].content(), "Recent; check failed");
        assert!(row[5].content().ends_with('s'));
        a.error_msg = "token refresh fetch failed (HTTP 429)".into();
        assert_eq!(next_step(&a).0, "Refresh throttled");
        a.error_msg =
            "token refreshed but saving profiles failed; affected aliases may need login".into();
        assert_eq!(next_step(&a).0, "Profile save failed");
        assert!(next_step(&a).1.contains("permissions"));
    }

    #[test]
    fn summary_separates_login_refresh_and_usage_failures() {
        let mut a = account(Some(100.0), Some(100.0), true);
        for (error, label) in [
            (
                "live refresh ownership unknown; check Claude Code login or Keychain access",
                "Check live login",
            ),
            (
                "expired token belongs to live login; let Claude Code refresh it",
                "Let Claude refresh",
            ),
            ("missing access token; log in again", "Login needed"),
            (
                "token refresh: authentication rejected (HTTP 401)",
                "Login needed",
            ),
            (
                "shared HTTP 429 delay; no request sent",
                "Usage check throttled",
            ),
            ("usage: access denied (HTTP 403)", "Access denied"),
            (
                "token refresh failed (network or invalid response)",
                "Check failed",
            ),
            (
                "credentials unavailable or invalid",
                "Cannot read saved login",
            ),
            ("no cached data; run claudectl status", "Usage unknown"),
            (
                "token refreshed but saving profiles failed",
                "Profile save failed",
            ),
        ] {
            a.error_msg = error.into();
            assert_eq!(next_step(&a).0, label);
            assert_eq!(summary_row(&a)[3].content(), "Unknown");
        }
        a.is_active = true;
        a.error_msg = "missing access token; log in again".into();
        assert_eq!(next_step(&a).1, "Open Claude Code and run /login");
        a.error_msg = "credentials unavailable or invalid".into();
        assert_eq!(next_step(&a).0, "Cannot read login");
        assert!(next_step(&a).1.contains("Keychain"));
        a.is_active = false;
        assert_eq!(next_step(&a).0, "Cannot read saved login");
        assert!(next_step(&a).1.contains("saved file permissions"));
        // A migrated profile has no local login by design.
        a.error_msg = MIGRATED.into();
        assert_eq!(
            next_step(&a),
            (
                "On server".to_string(),
                format!(
                    "claudectl server run {}",
                    claudectl::shell::quote_arg(&a.alias)
                )
            )
        );
    }

    #[test]
    fn summary_hides_stale_limits_and_preserves_cooldown_action() {
        let mut a = account(Some(100.0), Some(100.0), false);
        let now = chrono::Utc::now().timestamp();
        a.snapshot.fetched_at = Some(now - 3600);
        a.snapshot.valid_until = Some(now - 1);
        a.snapshot.next_fetch_at = Some(now + 600);
        let row = summary_row(&a);
        assert_eq!(row[2].content(), "Usage unknown");
        assert_eq!(row[3].content(), "Unknown");
        assert!(row[4].content().starts_with("Old:"));
        assert!(row[5].content().starts_with("Run status in"));
    }

    #[test]
    fn summary_reports_fresh_limits_and_keeps_token_expiry_out_of_login_advice() {
        let mut a = account(Some(100.0), Some(67.0), false);
        let now = chrono::Utc::now().timestamp();
        a.snapshot.fetched_at = Some(now);
        a.snapshot.valid_until = Some(now + 300);
        a.token_expiry_secs = Some(1);
        a.h5_reset = "in 3h 20m (Wed Sep 30 18:00)".into();
        let row = summary_row(&a);
        assert_eq!(row[2].content(), "5-hour limit reached");
        assert!(row[3].content().contains("5h: 100%"));
        assert_eq!(row[5].content(), "Resets in 3h 20m; or use another account");
        a.h5_pct = Some(0.0);
        assert_eq!(next_step(&a).0, "Within usage limits");
        a.d7_pct = Some(100.0);
        assert_eq!(next_step(&a).0, "Weekly limit reached");
        a.d7_pct = Some(10.0);
        a.fable_pct = Some(100.0);
        assert_eq!(next_step(&a).0, "Fable limit reached");
        a.d7_pct = None;
        a.fable_pct = None;
        assert_eq!(next_step(&a).0, "Usage unknown");
    }

    #[test]
    fn unknown_live_owner_blocks_saved_token_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = config::Paths::from_home(tmp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let store = AuthStore::file_only(paths.clone());
        let creds: api::CredentialsFile = serde_json::from_value(serde_json::json!({
            "claudeAiOauth": {"accessToken": "test-saved-access", "refreshToken": "test-saved-grant", "expiresAt": 1}
        })).unwrap();
        profile::save_profile_to(&paths, "saved", &creds, None).unwrap();
        std::fs::create_dir_all(paths.claude_credentials_file().parent().unwrap()).unwrap();
        std::fs::write(paths.claude_credentials_file(), "invalid test data").unwrap();
        let fetched =
            fetch_usages_with_refresh(&store, &paths, None, FetchMode::Refresh, async |_, _| {
                panic!("unknown live ownership must prevent refresh")
            })
            .unwrap();
        assert_eq!(fetched.len(), 1);
        assert!(
            fetched[0]
                .error
                .as_deref()
                .unwrap()
                .contains("ownership unknown")
        );
        assert_eq!(
            profile::get_profile_from(&paths, "saved")
                .unwrap()
                .read_credentials()
                .unwrap()
                .claude_ai_oauth
                .refresh_token
                .as_deref(),
            Some("test-saved-grant")
        );
    }

    #[test]
    fn saved_alias_cannot_refresh_the_live_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = config::Paths::from_home(tmp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let store = AuthStore::file_only(paths.clone());
        let creds: api::CredentialsFile = serde_json::from_value(serde_json::json!({
            "claudeAiOauth": {"accessToken": "test-live-access", "refreshToken": "test-live-grant", "expiresAt": 1}
        })).unwrap();
        store.write_credentials(&creds).unwrap();
        for alias in ["active", "duplicate"] {
            profile::save_profile_to(&paths, alias, &creds, None).unwrap();
        }
        profile::set_active_from(&paths, "active").unwrap();
        for mode in [FetchMode::Normal, FetchMode::Refresh, FetchMode::Cached] {
            let fetched = fetch_usages_with_refresh(&store, &paths, None, mode, async |_, _| {
                panic!("Claude Code owns the live grant")
            })
            .unwrap();
            assert_eq!(fetched.len(), 2);
            assert!(
                fetched
                    .iter()
                    .all(|f| f.error.as_deref().unwrap().contains("live login"))
            );
        }
        let live = store.read_credentials().unwrap();
        assert_eq!(
            live.claude_ai_oauth.refresh_token.as_deref(),
            Some("test-live-grant")
        );
        let key = UsageCache::key("test-live-access");
        std::fs::write(
            paths.claudectl_dir().join("usage/cache-v1.json"),
            serde_json::to_vec(&serde_json::json!({
                "entries": {key: {"usage": {"five_hour": {"utilization": 10}},
                    "fetched_at": chrono::Utc::now().timestamp(), "next_attempt": 0,
                    "failures": 0, "error": null}},
                "rate_until": 0, "rate_failures": 0, "next_request_ms": 0
            }))
            .unwrap(),
        )
        .unwrap();
        store
            .write_oauth_account(
                &serde_json::json!({"accountUuid":"earlier", "organizationUuid":"work"}),
            )
            .unwrap();
        let fresh =
            fetch_usages_with_refresh(&store, &paths, None, FetchMode::Refresh, async |_, _| {
                panic!("Claude Code owns the live grant")
            })
            .unwrap();
        assert_eq!(fresh.len(), 2);
        assert!(
            fresh
                .iter()
                .find(|row| row.is_active)
                .unwrap()
                .identity
                .is_none(),
            "an unidentified alias must not inherit a workspace from an earlier activation"
        );
        assert!(
            fresh
                .iter()
                .all(|f| f.snapshot.fresh && f.usage.is_some() && f.error.is_none())
        );

        // A direct login or a replaced alias can leave the active marker behind.
        // Its old name must never inherit the other login's cached usage.
        let mut unrelated = creds.clone();
        unrelated.claude_ai_oauth.access_token = "other-access".into();
        unrelated.claude_ai_oauth.refresh_token = Some("other-grant".into());
        profile::save_profile_to(&paths, "active", &unrelated, None).unwrap();
        let rows = fetch_usages_with_refresh(
            &store,
            &paths,
            Some("active"),
            FetchMode::Cached,
            async |_, _| panic!("reading cached status must not refresh"),
        )
        .unwrap();
        assert!(
            rows[0].usage.is_none(),
            "unverified active alias inherited live usage"
        );
        assert!(
            rows[0]
                .error
                .as_deref()
                .is_some_and(|message| message.contains("claudectl save <distinct-alias>"))
        );
    }

    #[test]
    fn status_keeps_a_replaced_alias_metadata_with_its_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = config::Paths::from_home(tmp.path().to_owned());
        paths.ensure_dirs().unwrap();
        let store = AuthStore::file_only(paths.clone());
        let save = |alias: &str, workspace: &str, plan: &str| {
            let credentials = serde_json::from_value(serde_json::json!({
                "claudeAiOauth": {"accessToken":workspace,"refreshToken":format!("fixture-{workspace}"),
                                  "subscriptionType":plan, "expiresAt":1}
            })).unwrap();
            profile::save_profile_to(
                &paths,
                alias,
                &credentials,
                Some(serde_json::json!({
                    "accountUuid":"member", "organizationUuid":workspace
                })),
            )
            .unwrap();
        };
        save("first", "probe", "team");
        save("second", "work", "team");
        save("third", "removed", "team");
        let rows =
            fetch_usages_with_refresh(&store, &paths, None, FetchMode::Normal, async |_, grant| {
                if grant.access_token == "probe" {
                    save("second", "personal", "pro");
                    profile::delete_profile_from(&paths, "third").unwrap();
                }
                anyhow::bail!("synthetic refresh unavailable")
            })
            .unwrap();
        let second = rows.iter().find(|row| row.alias == "second").unwrap();
        assert_eq!(second.plan.as_deref(), Some("pro"));
        assert_eq!(
            second
                .identity
                .as_ref()
                .unwrap()
                .organization_uuid
                .as_deref(),
            Some("personal")
        );
    }

    #[test]
    fn unverified_live_credentials_need_a_link_to_the_saved_profile_for_status() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = config::Paths::from_home(tmp.path().into());
        paths.ensure_dirs().unwrap();
        let store = AuthStore::file_only(paths.clone());
        let credentials = |value| {
            serde_json::from_value(serde_json::json!({
                "claudeAiOauth":{"accessToken":value}
            }))
            .unwrap()
        };
        let account = serde_json::json!({"accountUuid":"member", "organizationUuid":"work"});
        let saved = credentials("saved-fixture");
        profile::save_profile_to(&paths, "work", &saved, Some(account.clone())).unwrap();
        profile::set_active_from(&paths, "work").unwrap();
        store.write_oauth_account(&account).unwrap();
        store
            .write_credentials(&credentials("other-fixture"))
            .unwrap();
        let status = || fetch_usages_from(&store, &paths, Some("work"), FetchMode::Cached).unwrap();
        assert!(
            status()[0].identity.is_none(),
            "unverified fallback credentials were attributed to the workspace"
        );
        store.write_credentials(&saved).unwrap();
        assert!(status()[0].identity.is_some());
    }

    #[test]
    fn data_age_reports_freshness_separately_from_profile_errors() {
        let mut status = account(Some(10.0), Some(20.0), true);
        status.snapshot.fetched_at = Some(chrono::Utc::now().timestamp());
        status.snapshot.fresh = true;
        status.snapshot.valid_until = Some(i64::MAX);
        assert!(
            !render_row(&status, false, false)[7]
                .content()
                .contains("stale")
        );
        status.snapshot.valid_until = Some(chrono::Utc::now().timestamp() - 1);
        assert!(
            render_row(&status, false, false)[7]
                .content()
                .contains("stale")
        );
    }

    #[test]
    fn focused_status_obeys_saved_grant_cooldown_for_another_access_token() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = config::Paths::from_home(tmp.path().to_path_buf());
        let store = AuthStore::file_only(paths.clone());
        let creds: api::CredentialsFile = serde_json::from_value(serde_json::json!({
            "claudeAiOauth": {"accessToken": "different-access", "refreshToken": "shared-test-grant", "expiresAt": 1}
        })).unwrap();
        profile::save_profile_to(&paths, "two", &creds, None).unwrap();
        drop(UsageCache::open(&paths.claudectl_dir()).unwrap());
        let key = format!("refresh:{}", UsageCache::key("shared-test-grant"));
        let now = chrono::Utc::now().timestamp();
        std::fs::write(paths.claudectl_dir().join("usage/cache-v1.json"), serde_json::to_vec(&serde_json::json!({
            "entries": {key: {"usage": null, "fetched_at": null, "next_attempt": now + 600, "failures": 1, "error": "token refresh fetch failed (HTTP 429)"}},
            "rate_until": 0, "rate_failures": 0, "next_request_ms": 0
        })).unwrap()).unwrap();
        let fetched = fetch_usages_with_refresh(
            &store,
            &paths,
            Some("two"),
            FetchMode::Refresh,
            async |_, _| panic!("saved shared-grant cooldown must prevent token refresh"),
        )
        .unwrap();
        assert_eq!(fetched[0].snapshot.source, "cooldown");
        assert_eq!(fetched[0].snapshot.next_fetch_at, Some(now + 600));
    }

    #[test]
    fn shared_refresh_failure_is_not_retried_for_another_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = config::Paths::from_home(tmp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let store = AuthStore::file_only(paths.clone());
        for alias in ["one", "two"] {
            let creds: api::CredentialsFile = serde_json::from_value(serde_json::json!({
                "claudeAiOauth": {"accessToken": alias, "refreshToken": "shared-test-grant", "expiresAt": 1}
            })).unwrap();
            profile::save_profile_to(&paths, alias, &creds, None).unwrap();
        }
        let mut calls = 0;
        let fetched =
            fetch_usages_with_refresh(&store, &paths, None, FetchMode::Refresh, async |_, _| {
                calls += 1;
                anyhow::bail!("test refresh unavailable")
            })
            .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(fetched.len(), 2);
        assert!(
            fetched
                .iter()
                .all(|f| f.error.is_some() && f.usage.is_none())
        );
        let state: serde_json::Value = serde_json::from_slice(
            &std::fs::read(paths.claudectl_dir().join("usage/cache-v1.json")).unwrap(),
        )
        .unwrap();
        for alias in ["one", "two"] {
            assert_eq!(state["entries"][UsageCache::key(alias)]["failures"], 1);
        }
        let cached =
            fetch_usages_with_refresh(&store, &paths, None, FetchMode::Cached, async |_, _| {
                panic!("cached status must not refresh")
            })
            .unwrap();
        assert_eq!(cached.len(), 2);
    }

    #[test]
    fn shared_refresh_grant_is_rotated_once_and_saved_to_both_aliases() {
        check_shared_refresh(None, None);
    }

    #[test]
    fn rotation_updates_unexpired_siblings_in_either_order_and_focused_status() {
        check_shared_refresh(Some("one"), None);
        check_shared_refresh(Some("two"), None);
        check_shared_refresh(Some("one"), Some("one"));
    }

    fn check_shared_refresh(expired_alias: Option<&str>, focused: Option<&str>) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = config::Paths::from_home(tmp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let store = AuthStore::file_only(paths.clone());
        let live: api::CredentialsFile = serde_json::from_value(serde_json::json!({
            "claudeAiOauth": {"accessToken": "different-live-access", "refreshToken": "different-live-grant", "expiresAt": 1}
        })).unwrap();
        store.write_credentials(&live).unwrap();
        let creds: api::CredentialsFile = serde_json::from_value(serde_json::json!({
            "claudeAiOauth": {"accessToken": "old-test-access", "refreshToken": "test-grant", "expiresAt": 1}
        })).unwrap();
        for alias in ["one", "two"] {
            let mut creds = creds.clone();
            creds
                .extra
                .insert("aliasMarker".into(), serde_json::json!(alias));
            if expired_alias.is_some_and(|expired| expired != alias) {
                creds.claude_ai_oauth.access_token = "valid-test-access".into();
                creds.claude_ai_oauth.expires_at =
                    Some(chrono::Utc::now().timestamp_millis() + 3600000);
            }
            profile::save_profile_to(&paths, alias, &creds, None).unwrap();
        }
        profile::save_profile_to(&paths, "broken", &live, None).unwrap();
        std::fs::write(
            paths.profiles_dir().join("broken/credentials.json"),
            "invalid test data",
        )
        .unwrap();
        // A cached result for the new token isolates the token endpoint boundary.
        std::fs::create_dir_all(paths.claudectl_dir().join("usage")).unwrap();
        let entries: serde_json::Map<String, serde_json::Value> =
            ["rotated-test-access", "valid-test-access"]
                .into_iter()
                .map(|token| {
                    (
                        UsageCache::key(token),
                        serde_json::json!({
                            "usage": {"five_hour": {"utilization": 10}},
                            "fetched_at": chrono::Utc::now().timestamp(), "next_attempt": 0,
                            "failures": 0, "error": null
                        }),
                    )
                })
                .collect();
        std::fs::write(
            paths.claudectl_dir().join("usage/cache-v1.json"),
            serde_json::to_vec(&serde_json::json!({
                "entries": entries,
                "rate_until": 0, "rate_failures": 0, "next_request_ms": 0
            }))
            .unwrap(),
        )
        .unwrap();
        let mut calls = 0;
        let fetched = fetch_usages_with_refresh(
            &store,
            &paths,
            focused,
            FetchMode::Normal,
            async |_, old| {
                calls += 1;
                let mut rotated = old.clone();
                let switched = profile::switch_to(&store, &paths, "one");
                assert!(switched.is_err(), "switch must not commit during refresh");
                rotated.access_token = "rotated-test-access".into();
                rotated.refresh_token = Some(format!("rotated-test-grant-{calls}"));
                rotated.expires_at = Some(chrono::Utc::now().timestamp_millis() + 3600000);
                Ok(rotated)
            },
        )
        .unwrap();
        assert_eq!(calls, 1, "aliases must share one refresh grant");
        assert_eq!(fetched.len(), if focused.is_some() { 1 } else { 3 });
        assert!(
            fetched
                .iter()
                .filter(|f| f.alias != "broken")
                .all(|f| f.snapshot.fresh && f.error.is_none())
        );
        for alias in ["one", "two"] {
            let saved = profile::get_profile_from(&paths, alias)
                .unwrap()
                .read_credentials()
                .unwrap();
            assert_eq!(saved.extra["aliasMarker"], alias);
            assert_eq!(
                saved.claude_ai_oauth.refresh_token.as_deref(),
                Some("rotated-test-grant-1")
            );
        }
    }

    fn account(h5: Option<f64>, d7: Option<f64>, is_error: bool) -> AccountStatus {
        AccountStatus {
            alias: "a@x".to_string(),
            label: None,
            snapshot: Snapshot {
                fresh: !is_error,
                source: "live",
                ..Snapshot::default()
            },
            h5_pct: h5,
            d7_pct: d7,
            h5_reset: "-".to_string(),
            d7_reset: "-".to_string(),
            opus_pct: None,
            sonnet_pct: None,
            fable_pct: None,
            has_fable_limit: false,
            token_expiry_secs: None,
            is_active: false,
            is_error,
            error_msg: String::new(),
            on_server: false,
        }
    }

    fn fetched_json(alias: &str, usage: &str, plan: Option<&str>) -> FetchedUsage {
        FetchedUsage {
            alias: alias.into(),
            plan: plan.map(str::to_string),
            usage: Some(serde_json::from_str(usage).unwrap()),
            snapshot: Snapshot {
                fresh: true,
                fetched_at: Some(1_000),
                valid_until: Some(2_000),
                ..Snapshot::default()
            },
            ..FetchedUsage::default()
        }
    }

    fn server(alias: &str, usage: &str) -> FetchedUsage {
        FetchedUsage {
            on_server: true,
            ..fetched_json(alias, usage, None)
        }
    }

    #[test]
    fn compact_status_is_one_line_per_account_with_the_best_marked_and_one_next_line() {
        let now = 1_500;
        let off = r#""extra_usage":{"is_enabled":false}"#;
        let rows = [
            server(
                "amir3@sawmills.ai",
                &format!(
                    r#"{{"five_hour":{{"utilization":2,"resets_at":"1970-01-01T13:17:00Z"}},"seven_day":{{"utilization":0}},{off}}}"#
                ),
            ),
            server(
                "amir4@sawmills.ai",
                &format!(
                    r#"{{"five_hour":{{"utilization":0}},"seven_day":{{"utilization":98,"resets_at":"1970-01-05T00:00:00Z"}},"limits":[{{"kind":"weekly_scoped","percent":100,"scope":{{"model":{{"id":null,"display_name":"Fable"}},"surface":null}}}}],{off}}}"#
                ),
            ),
            FetchedUsage {
                is_active: true,
                ..fetched_json(
                    "amir7@sawmills.ai",
                    r#"{"five_hour":{"utilization":4},"seven_day":{"utilization":93,"resets_at":"1970-01-02T03:25:00Z"},"extra_usage":{"is_enabled":false}}"#,
                    Some("max"),
                )
            },
        ];
        let refs: Vec<&FetchedUsage> = rows.iter().collect();
        let text = compact(&refs, now, false);
        let lines: Vec<&str> = text.lines().collect();
        // Header, three accounts, a blank line, one Next line.
        assert_eq!(lines.len(), 6, "{text}");
        assert!(
            lines[0].contains("Account") && lines[0].contains("Fable"),
            "{text}"
        );
        assert!(
            lines[0].contains("Plan")
                && lines[0].contains("Window resets")
                && lines[0].contains("Offers"),
            "{text}"
        );
        // Short names: the shared domain is dropped.
        let amir3 = lines.iter().find(|l| l.contains("amir3")).unwrap();
        assert!(!amir3.starts_with("→ "), "{text}");
        assert!(!amir3.contains("@sawmills.ai"), "{text}");
        assert!(amir3.contains("ready"), "{text}");
        assert!(amir3.contains("5h in 12h 52m"), "{text}");
        let amir4 = lines.iter().find(|l| l.contains("amir4")).unwrap();
        assert!(amir4.contains("Fable limit"), "{text}");
        let amir7 = lines.iter().find(|l| l.contains("amir7")).unwrap();
        // A known weekly reset wins over amir3's unknown reset, despite less room.
        assert!(amir7.starts_with("→ "), "{text}");
        assert!(
            amir7.contains("low (week)") && amir7.contains("week in 1d 3h"),
            "{text}"
        );
        assert!(
            amir7.contains("local login, waiting for Claude Code to refresh"),
            "{text}"
        );
        assert_eq!(
            *lines.last().unwrap(),
            "Next: claudectl use amir7@sawmills.ai"
        );
        // No repeated commands, no disclaimer footer, no box drawing.
        assert_eq!(text.matches("claudectl").count(), 1, "{text}");
        assert!(!text.contains('│'), "{text}");
    }

    /// Prints the old summary table and the new compact view for the same synthetic
    /// accounts, for the PR's before/after evidence:
    /// `cargo test --bin claudectl print_before_and_after -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn print_before_and_after() {
        // Real time: the old table reads the wall clock for freshness.
        let now = chrono::Utc::now().timestamp();
        let at = |secs: i64| {
            chrono::DateTime::from_timestamp(now + secs, 0)
                .unwrap()
                .to_rfc3339()
        };
        let (h5, wk) = (at(12 * 3600 + 27 * 60), at(2 * 86400 + 3 * 3600));
        let w = |five: f64, week: f64, fable: Option<f64>| {
            let fable = fable.map_or(String::new(), |p| {
                format!(r#","limits":[{{"kind":"weekly_scoped","percent":{p},"scope":{{"model":{{"id":null,"display_name":"Fable"}},"surface":null}}}}]"#)
            });
            format!(
                r#"{{"five_hour":{{"utilization":{five},"resets_at":"{h5}"}},"seven_day":{{"utilization":{week},"resets_at":"{wk}"}},"extra_usage":{{"is_enabled":false}}{fable}}}"#
            )
        };
        let mut rows = vec![
            server("amir3@sawmills.ai", &w(2.0, 0.0, Some(0.0))),
            server("amir2@sawmills.ai", &w(3.0, 1.0, Some(0.0))),
            server("amir@sawmills.ai", &w(55.0, 76.0, Some(16.0))),
            server("amir4@sawmills.ai", &w(0.0, 98.0, Some(100.0))),
            server("amir5@sawmills.ai", &w(0.0, 100.0, Some(100.0))),
            server("amir6@sawmills.ai", &w(0.0, 100.0, Some(79.0))),
        ];
        rows.push(FetchedUsage {
            is_active: true,
            ..fetched_json("amir7@sawmills.ai", &w(4.0, 93.0, Some(17.0)), Some("max"))
        });
        for row in &mut rows {
            row.snapshot.fetched_at = Some(now - 30);
            row.snapshot.valid_until = Some(now + 270);
        }
        let accounts: Vec<AccountStatus> = rows.iter().map(to_account_status).collect();
        println!("=== BEFORE: claudectl status (v0.1.18 summary table) ===");
        println!("{}", summary_table(&accounts, true));
        let refs: Vec<&FetchedUsage> = rows.iter().collect();
        println!("=== AFTER: claudectl ===");
        print!("{}", compact(&refs, now, false));
    }

    #[test]
    fn compact_status_without_a_usable_account_says_what_to_do() {
        let now = 1_500;
        let full = server(
            "a@x.io",
            r#"{"five_hour":{"utilization":100},"seven_day":{"utilization":1},"extra_usage":{"is_enabled":false}}"#,
        );
        let text = compact(&[&full], now, false);
        assert!(text.contains("5h limit"), "{text}");
        assert!(
            text.lines()
                .last()
                .unwrap()
                .starts_with("Next: claudectl status --details"),
            "{text}"
        );
        assert_eq!(
            compact(&[], now, false).lines().last().unwrap(),
            "Next: claudectl server connect <server-url> --name <machine>, then claudectl add <name>"
        );
    }

    #[test]
    fn compact_status_points_a_local_best_account_at_use() {
        let now = 1_500;
        let local = fetched_json(
            "work",
            r#"{"five_hour":{"utilization":1},"seven_day":{"utilization":1},"extra_usage":{"is_enabled":false}}"#,
            Some("max"),
        );
        assert_eq!(
            compact(&[&local], now, false).lines().last().unwrap(),
            "Next: claudectl use work"
        );
    }

    #[test]
    fn compact_next_lines_quote_an_account_name_a_shell_would_run() {
        let now = 1_500;
        // Room but extra usage not known off: named, never picked, and quoted.
        let may_bill = r#"{"five_hour":{"utilization":1},"seven_day":{"utilization":1}}"#;
        let remote = server("work; touch PWNED", may_bill);
        assert_eq!(
            compact(&[&remote], now, false).lines().last().unwrap(),
            "Next: claudectl run 'work; touch PWNED'   (not picked automatically: it may bill)"
        );
        let local = fetched_json("my work", may_bill, Some("max"));
        assert_eq!(
            compact(&[&local], now, false).lines().last().unwrap(),
            "Next: claudectl use 'my work'   (not picked automatically: it may bill)"
        );
        let free = fetched_json(
            "my work",
            r#"{"five_hour":{"utilization":1},"seven_day":{"utilization":1},"extra_usage":{"is_enabled":false}}"#,
            Some("max"),
        );
        assert_eq!(
            compact(&[&free], now, false).lines().last().unwrap(),
            "Next: claudectl use 'my work'"
        );
    }

    #[test]
    fn compact_shows_a_known_limit_without_a_week_figure() {
        let full = server(
            "amir3@sawmills.ai",
            r#"{"five_hour":{"utilization":100},"extra_usage":{"is_enabled":false}}"#,
        );
        let text = compact(&[&full], 1_500, false);
        let row = text.lines().find(|l| l.contains("amir3")).unwrap();
        assert!(row.contains("5h limit"), "{text}");
        assert!(!text.contains("(picks"), "{text}");
    }

    #[test]
    fn focused_billing_advice_uses_the_full_alias() {
        let billed = server(
            "work@example.org",
            r#"{"five_hour":{"utilization":1},"seven_day":{"utilization":1}}"#,
        );
        let text = compact(&[&billed], 1500, true);
        assert!(
            text.lines()
                .last()
                .unwrap()
                .contains("claudectl run work@example.org ")
        );
    }

    #[test]
    fn focused_launch_treats_an_option_like_alias_as_the_account() {
        use clap::Parser;

        let usage = r#"{"five_hour":{"utilization":1},"seven_day":{"utilization":1},"extra_usage":{"is_enabled":false}}"#;
        let remote = server("--failover", usage);
        let output = compact(&[&remote], 1_500, true);
        let command = output
            .lines()
            .last()
            .unwrap()
            .strip_prefix("Next: ")
            .unwrap();
        assert_eq!(command, "claudectl run --account=--failover");
        let parsed = crate::Cli::try_parse_from(command.split_whitespace()).unwrap();
        assert!(matches!(parsed.command, Some(crate::Commands::Run {
            named_account: Some(name), failover: false, account: None, ..
        }) if name == "--failover"));

        let local = fetched_json("--help", usage, Some("max"));
        let output = compact(&[&local], 1_500, true);
        assert_eq!(output.lines().last(), Some("Next: claudectl use -- --help"));
    }

    #[test]
    fn compact_marks_every_account_that_may_bill() {
        let may_bill = r#"{"five_hour":{"utilization":1},"seven_day":{"utilization":1}}"#;
        let remote = server("amir3@sawmills.ai", may_bill);
        let text = compact(&[&remote], 1_500, false);
        let row = text.lines().find(|l| l.contains("amir3")).unwrap();
        assert!(row.contains("ready (may bill)"), "{text}");
    }

    #[test]
    fn billing_class_follows_extra_usage_and_plan() {
        let rate = fetched_json(
            "a",
            r#"{"five_hour":{"utilization":10},"extra_usage":{"is_enabled":false}}"#,
            Some("max"),
        );
        let no_extra = fetched_json("d", r#"{"five_hour":{"utilization":10}}"#, Some("max"));
        let null_extra = fetched_json(
            "e",
            r#"{"five_hour":{"utilization":10},"extra_usage":{"is_enabled":null}}"#,
            Some("max"),
        );
        let billed = fetched_json(
            "b",
            r#"{"five_hour":{"utilization":10},"extra_usage":{"is_enabled":true,"used_credits":3}}"#,
            Some("max"),
        );
        let no_plan = fetched_json("c", r#"{"five_hour":{"utilization":10}}"#, None);
        let class = |f: &FetchedUsage| billing_class(f.usage.as_ref(), f.plan.as_deref());
        assert_eq!(class(&rate), "rate_limited");
        assert_eq!(class(&billed), "usage_based");
        assert_eq!(class(&no_plan), "unknown");
        assert_eq!(
            class(&no_extra),
            "unknown",
            "missing extra_usage is not proof"
        );
        assert_eq!(
            class(&null_extra),
            "unknown",
            "null is_enabled is not proof"
        );
        assert_eq!(
            billing_class(rate.usage.as_ref(), Some("  ")),
            "unknown",
            "blank plan"
        );
        assert_eq!(billing_class(None, Some("max")), "unknown");
    }

    #[test]
    fn exhausted_counts_model_scoped_and_fable_limits() {
        let usage = |json: &str| serde_json::from_str::<UsageResponse>(json).unwrap();
        assert!(!exhausted(&usage(r#"{"five_hour":{"utilization":99.9}}"#)));
        assert!(exhausted(&usage(
            r#"{"seven_day_opus":{"utilization":100}}"#
        )));
        assert!(exhausted(&usage(
            r#"{"seven_day_sonnet":{"utilization":100}}"#
        )));
        assert!(exhausted(&usage(
            r#"{"limits":[{"kind":"weekly_scoped","percent":100,"scope":{"model":{"display_name":"Fable"}}}]}"#
        )));
    }

    /// The JSON contract of `status --json` version 1 (SAW-12696): readers may rely on every
    /// key below with this type. New keys may be added; none may go or change type.
    #[test]
    fn status_json_version_1_keeps_every_key_and_type() {
        use serde_json::Value;
        let off = r#""extra_usage":{"is_enabled":false,"used_credits":0}"#;
        let local = fetched_json(
            "work",
            &format!(
                r#"{{"five_hour":{{"utilization":20,"resets_at":"2026-10-07T10:00:00Z"}},"seven_day":{{"utilization":30}},{off}}}"#
            ),
            Some("max"),
        );
        let remote = server(
            "amir3@sawmills.ai",
            &format!(
                r#"{{"five_hour":{{"utilization":2}},"seven_day":{{"utilization":1}},{off}}}"#
            ),
        );
        let view = claudectl::central::ServerView::NotConnected;
        let report = report_json(&[local], &view, &[remote], 1_500, false);
        let is = |v: &Value, kind: &str| match kind {
            "string" => v.is_string(),
            "bool" => v.is_boolean(),
            "number" => v.is_number(),
            "array" => v.is_array(),
            "object" => v.is_object(),
            "string|null" => v.is_string() || v.is_null(),
            "number|null" => v.is_number() || v.is_null(),
            "bool|null" => v.is_boolean() || v.is_null(),
            "object|null" => v.is_object() || v.is_null(),
            _ => unreachable!(),
        };
        let check = |v: &Value, keys: &[(&str, &str)], at: &str| {
            for (key, kind) in keys {
                assert!(v.get(*key).is_some(), "{at}.{key} missing: {v}");
                assert!(is(&v[*key], kind), "{at}.{key} is not {kind}: {v}");
            }
        };
        assert_eq!(report["version"], 1);
        check(
            &report,
            &[
                ("version", "number"),
                ("accounts", "array"),
                ("server", "object"),
                ("best", "string|null"),
                ("next", "string"),
            ],
            "report",
        );
        check(
            &report["server"],
            &[
                ("state", "string"),
                ("error", "string|null"),
                ("accounts", "array"),
            ],
            "server",
        );
        let account_keys = [
            ("alias", "string"),
            ("label", "string|null"),
            ("active", "bool"),
            ("plan", "string|null"),
            ("pace_points", "number|null"),
            ("billing_class", "string"),
            ("exhausted", "bool|null"),
            ("windows", "object"),
            ("limit_reset_offers", "array"),
            ("extra_usage", "object|null"),
            ("token_expires_in_seconds", "number|null"),
            ("usage_age_seconds", "number|null"),
            ("usage_stale", "bool"),
            ("error", "string|null"),
            // Added in SAW-12696 (additive).
            ("state", "object"),
            ("billed", "bool"),
            ("fresh", "bool"),
            ("on_server", "bool"),
        ];
        let local = &report["accounts"][0];
        check(local, &account_keys, "accounts[0]");
        let remote = &report["server"]["accounts"][0];
        check(remote, &account_keys, "server.accounts[0]");
        check(remote, &[("available", "bool")], "server.accounts[0]");
        for window in [
            "five_hour",
            "seven_day",
            "seven_day_opus",
            "seven_day_sonnet",
            "fable_weekly",
        ] {
            assert!(local["windows"].get(window).is_some(), "windows.{window}");
        }
        check(
            &local["windows"]["five_hour"],
            &[
                ("used_percent", "number|null"),
                ("resets_at", "string|null"),
            ],
            "windows.five_hour",
        );
        check(
            &local["state"],
            &[("kind", "string"), ("window", "string|null")],
            "state",
        );
        assert_eq!(local["state"]["kind"], "ready");
        assert_eq!(local["on_server"], false);
        assert_eq!(remote["on_server"], true);
        // The new top-level fields agree with the compact view.
        assert_eq!(report["best"], "amir3@sawmills.ai");
        // Short names only when every account shares a domain; "work" has none.
        assert_eq!(report["next"], "claudectl run   (picks amir3@sawmills.ai)");
    }

    fn strip_ansi(text: &str) -> String {
        let mut out = String::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                // CSI: ESC [ ... final byte in @..~
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) && c != '[' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }
    #[test]
    fn strip_ansi_removes_colour_codes_only() {
        assert_eq!(strip_ansi("\u{1b}[38;5;2m20%\u{1b}[39m ┆ x"), "20% ┆ x");
    }

    /// The `status --details` table contract (SAW-12696): autoreview and fleet scripts split
    /// rows on "│" and "┆" and find columns by these header names.
    #[test]
    fn status_details_table_keeps_its_columns_and_cells() {
        let fable = fetched_json(
            "amir4@sawmills.ai",
            r#"{"five_hour":{"utilization":7},"seven_day":{"utilization":98},"limits":[{"kind":"weekly_scoped","percent":100,"scope":{"model":{"id":null,"display_name":"Fable"},"surface":null}}]}"#,
            Some("max"),
        );
        let plain = fetched_json(
            "work",
            r#"{"five_hour":{"utilization":20},"seven_day":{"utilization":30}}"#,
            Some("max"),
        );
        let accounts: Vec<AccountStatus> = [&fable, &plain]
            .into_iter()
            .map(to_account_status)
            .collect();
        // Colour codes appear when the test runs in a terminal: compare the plain text.
        let text = strip_ansi(&details_table(&accounts));
        let rows: Vec<Vec<String>> = text
            .lines()
            .filter(|l| l.starts_with('│'))
            .map(|l| {
                l.trim_matches('│')
                    .split('┆')
                    .map(|c| c.trim().to_string())
                    .collect()
            })
            .collect();
        assert_eq!(
            rows[0],
            [
                "Account",
                "5h",
                "5h Reset",
                "7d",
                "7d Reset",
                "Fable 7d",
                "Token expiry",
                "Account capacity",
                "Data age",
                "Next fetch",
                "Usage fetch"
            ],
            "{text}"
        );
        let work = rows.iter().find(|r| r[0] == "work").expect("work row");
        assert_eq!(work.len(), rows[0].len(), "{text}");
        assert_eq!(work[1], "20%", "{text}");
        assert_eq!(work[3], "30%", "{text}");
        let amir4 = rows
            .iter()
            .find(|r| r[0] == "amir4@sawmills.ai")
            .expect("amir4 row");
        assert_eq!(amir4[5], "100%", "{text}");
        // The two notes follow the table directly, one per line, with no blank line between
        // (as the three println! calls before SAW-12696 printed them).
        let tail: Vec<&str> = text.lines().rev().take(2).collect();
        assert_eq!(
            tail,
            [
                "Cached data can lag by 5m. HTTP 429 limits usage checks, not proof of exhausted capacity.",
                "Percentages are used capacity. Fetch success does not prove model access."
            ],
            "{text}"
        );
        assert!(text.ends_with("capacity.\n"), "{text}");
        assert!(!text.contains("\n\n"), "{text}");
    }

    #[test]
    fn status_json_has_a_stable_versioned_shape() {
        let mut a = fetched_json(
            "b-work",
            r#"{"five_hour":{"utilization":20,"resets_at":"2026-10-07T10:00:00Z"},
                "seven_day":{"utilization":100},
                "extra_usage":{"is_enabled":false,"used_credits":0}}"#,
            Some("team"),
        );
        a.label = Some("Team seat".into());
        a.is_active = true;
        a.token_expiry_secs = Some(1_500 + 600);
        let mut failed = FetchedUsage {
            alias: "a-broken".into(),
            error: Some("credentials unavailable or invalid".into()),
            ..FetchedUsage::default()
        };
        failed.snapshot.fresh = false;
        failed.token_expiry_secs = Some(1_000);
        let report = status_json(&[a, failed], 1_500);
        assert_eq!(report["version"], 1);
        let accounts = report["accounts"].as_array().unwrap();
        assert_eq!(accounts[0]["alias"], "a-broken", "sorted by alias");
        assert_eq!(accounts[0]["billing_class"], "unknown");
        assert_eq!(accounts[0]["exhausted"], serde_json::Value::Null);
        assert_eq!(accounts[0]["usage_stale"], true);
        assert_eq!(accounts[0]["error"], "credentials unavailable or invalid");
        assert_eq!(accounts[0]["limit_reset_offers"], serde_json::json!([]));
        assert_eq!(accounts[0]["token_expires_in_seconds"], 0, "expired");
        let b = &accounts[1];
        assert_eq!(b["label"], "Team seat");
        assert_eq!(b["active"], true);
        assert_eq!(b["plan"], "team");
        assert_eq!(b["billing_class"], "rate_limited");
        assert_eq!(b["exhausted"], true);
        assert_eq!(b["windows"]["five_hour"]["used_percent"], 20.0);
        assert_eq!(
            b["windows"]["five_hour"]["resets_at"],
            "2026-10-07T10:00:00Z"
        );
        assert_eq!(b["windows"]["seven_day_opus"], serde_json::Value::Null);
        assert_eq!(b["extra_usage"]["enabled"], false);
        assert_eq!(b["token_expires_in_seconds"], 600);
        assert_eq!(b["usage_age_seconds"], 500);
        assert_eq!(b["usage_stale"], false);
        assert_eq!(b["limit_reset_offers"], serde_json::json!([]));
    }

    #[test]
    fn label_column_appears_only_when_an_account_has_a_label() {
        let plain = fresh_account(Some(20.0), Some(30.0), false);
        let table = summary_table(std::slice::from_ref(&plain), true).to_string();
        assert!(!table.contains("Label"), "{table}");
        let mut labelled = fresh_account(Some(20.0), Some(30.0), false);
        labelled.label = Some("Team seat".into());
        let table = summary_table(&[plain, labelled], true).to_string();
        assert!(
            table.contains("Label") && table.contains("Team seat"),
            "{table}"
        );
    }

    #[test]
    fn weekly_exhaustion_is_distinct_from_fetch_success() {
        let a = account(Some(0.0), Some(100.0), false);
        let cells: Vec<_> = render_row(&a, false, false)
            .into_iter()
            .map(|c| c.content())
            .collect();
        assert!(cells.iter().any(|c| c == "weekly limit reached"));
    }

    #[test]
    fn availability_score_orders_correctly() {
        let fresh = account(Some(5.0), Some(10.0), false).availability_score();
        let busy = account(Some(70.0), Some(60.0), false).availability_score();
        let h5_out = account(Some(100.0), Some(20.0), false).availability_score();
        let d7_out = account(Some(20.0), Some(100.0), false).availability_score();
        let both_out = account(Some(100.0), Some(100.0), false).availability_score();
        let error = account(None, None, true).availability_score();

        assert!(fresh < busy);
        assert!(busy < h5_out);
        assert!(h5_out < d7_out);
        assert!(d7_out < both_out);
        assert!(both_out < error);
    }

    #[test]
    fn render_row_column_count() {
        for a in [
            account(Some(10.0), Some(20.0), false),
            account(None, None, true),
        ] {
            assert_eq!(render_row(&a, false, false).len(), 10);
            assert_eq!(render_row(&a, true, false).len(), 12);
            assert_eq!(render_row(&a, false, true).len(), 11);
            assert_eq!(render_row(&a, true, true).len(), 13);
        }
    }

    #[test]
    fn fable_column_shows_weekly_usage() {
        let mut a = account(Some(10.0), Some(20.0), false);
        a.fable_pct = Some(100.0);
        assert_eq!(render_row(&a, false, true)[5].content(), "100%");
        assert_eq!(render_row(&a, true, true)[7].content(), "100%");

        a.fable_pct = None;
        assert_eq!(render_row(&a, false, true)[5].content(), "-");
    }

    #[test]
    fn fable_limit_without_percent_still_shows_column() {
        let usage: UsageResponse = serde_json::from_str(
            r#"{"limits":[{"kind":"weekly_scoped","percent":null,
                "scope":{"model":{"display_name":"Fable"}}}]}"#,
        )
        .unwrap();
        let status = to_account_status(&FetchedUsage {
            alias: "a@x".to_string(),
            usage: Some(usage),
            token_expiry_secs: None,
            is_active: false,
            error: None,
            ..FetchedUsage::default()
        });
        assert!(show_fable_column(&[status]));
        assert!(!show_fable_column(&[account(Some(1.0), Some(1.0), false)]));
    }

    #[test]
    fn rate_limit_does_not_replace_token_expiry() {
        let mut a = account(None, None, true);
        a.token_expiry_secs = Some(chrono::Utc::now().timestamp() + 7200);
        a.error_msg = "rate limited (HTTP 429); retry in 207s".into();
        for show_models in [false, true] {
            let row = render_row(&a, show_models, false);
            assert!(row[row.len() - 5].content().contains('h'));
            assert!(row[row.len() - 1].content().ends_with(&a.error_msg));
        }
        a.token_expiry_secs = Some(1);
        let row = render_row(&a, false, false);
        assert_eq!(row[5].content(), "expired");
        assert!(row[9].content().ends_with(&a.error_msg));
    }

    #[test]
    fn format_duration_cases() {
        assert_eq!(format_duration(3 * 86400 + 4 * 3600), "3d 4h");
        assert_eq!(format_duration(2 * 3600 + 5 * 60), "2h 05m");
        assert_eq!(format_duration(9 * 60), "9m");
    }
}

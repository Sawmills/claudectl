//! Admission for automatic renewal/failover and session-local authentication recovery.
//! A rejected grant bypasses quiet timing. Holds and exit intent veto automatic restarts.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::os::unix::{
    ffi::OsStrExt,
    fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt},
};
use std::process::Command;
use std::sync::Mutex;

/// Serialize hold/hook publication with the final restart admission and signal.
pub(super) fn admission(directory: &Path) -> Result<File> {
    admission_lock(directory, "restart.lock", true)
}

pub(super) fn try_admission(directory: &Path) -> Result<File> {
    admission_lock(directory, "restart.lock", false)
}

/// Order native SessionEnd publication with signal delivery. No holder reads hook input
/// or waits for workload admission under this lock. A nonempty file marks an owned stop.
pub(super) fn signal_order(directory: &Path, wait: bool) -> Result<File> {
    admission_lock(directory, "restart-signal.lock", wait)
}

fn try_hook_admission(directory: &Path) -> Result<File> {
    admission_lock(directory, "hook.lock", false)
}

fn admission_lock(directory: &Path, name: &str, wait: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join(name))?;
    if wait {
        file.lock()?;
    } else {
        file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => {
                std::io::Error::from(std::io::ErrorKind::WouldBlock)
            }
            error => std::io::Error::other(error),
        })?;
    }
    Ok(file)
}

/// Serialize recorded hook events with final restart admission, before `restart.lock`.
/// Pending intent is published before this lock so admission can see waiting hooks.
pub(super) fn hook_admission(directory: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("hook.lock"))?;
    #[cfg(test)]
    let _ = File::create(directory.join("hook.lock.opened"));
    file.lock()?;
    Ok(file)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Cause {
    Renewal,
    AuthRecovery,
    Failover,
}

#[derive(PartialEq, Eq)]
enum CheckMode {
    Restart,
    ObserveLimit,
    ObserveLoginLoss,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Forced {
    AuthRecovery,
    RenewalDeadline,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RecoveryFailure {
    NoSession,
    Observe,
    Acquire,
    ReplacementRejected,
    UnusableReplacement,
    StatusPublish,
    Signal,
    SessionEndIntent,
    Spawn,
    Teardown,
    Persist,
    Resume,
}

enum RecoveryEvent {
    Forced(Forced, Revisions),
    Failed(RecoveryFailure, Revisions),
}

#[derive(Clone, Default)]
pub(super) struct Revisions {
    held: Option<String>,
    cached: Option<String>,
    current: Option<String>,
    held_expires_at: Option<i64>,
    auth_failed_at: Option<i64>,
    child_pid: Option<u32>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct FailureStreak {
    session_id: Option<String>,
    count: u64,
}

struct CachedStreak {
    directory: PathBuf,
    streak: FailureStreak,
}

enum StreakEvent {
    Failed,
    Succeeded,
}

// Retain flood control across monitor threads even when the run directory is unwritable.
static FAILURE_STREAKS: Mutex<VecDeque<CachedStreak>> = Mutex::new(VecDeque::new());
const MAX_CACHED_STREAKS: usize = 128;

fn update_streak(
    directory: &Path,
    session: Option<&str>,
    stored: Option<FailureStreak>,
    event: StreakEvent,
) -> FailureStreak {
    let mut cache = FAILURE_STREAKS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let cached = cache
        .iter()
        .position(|entry| entry.directory == directory)
        .and_then(|index| cache.remove(index))
        .map(|entry| entry.streak);
    let mut streak = cached
        .or(stored)
        .filter(|streak| streak.session_id.as_deref() == session)
        .unwrap_or_default();
    streak.session_id = session.map(str::to_owned);
    streak.count = match event {
        StreakEvent::Failed => streak.count.saturating_add(1),
        StreakEvent::Succeeded => 0,
    };
    if cache.len() >= MAX_CACHED_STREAKS {
        cache.pop_front();
    }
    cache.push_back(CachedStreak {
        directory: directory.to_path_buf(),
        streak: streak.clone(),
    });
    streak
}

fn stored_streak(directory: &Path) -> Result<FailureStreak> {
    match private_read(&directory.join("recovery-failures.json")) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(FailureStreak::default())
        }
        Err(error) => Err(error),
    }
}

pub(super) fn recovery_succeeded(directory: &Path, session: Option<&str>) {
    let streak = update_streak(directory, session, None, StreakEvent::Succeeded);
    let _ = atomic(&directory.join("recovery-failures.json"), &streak);
}

fn append_restart_record(home: &Path, record: &Value) -> Result<()> {
    let mut file = open_restart_journal(home)?;
    if write_restart_line(&mut file, record)? != 0 {
        bail!("incomplete restart event append");
    }
    file.sync_data()?;
    Ok(())
}

/// Record the final prompt handoff for an authentication-recovery restart. The
/// handoff is diagnostic only, so a journal failure must not strand the relaunch.
pub(super) struct ContinuationRecord<'a> {
    pub(super) session: Option<&'a str>,
    pub(super) cause: Cause,
    pub(super) auth_recovery: bool,
    pub(super) auth_failed_at: Option<i64>,
    pub(super) cron_recovery: bool,
    pub(super) sent: bool,
    pub(super) reason: &'a str,
}

pub(super) fn continuation_record(home: &Path, directory: &Path, record: ContinuationRecord<'_>) {
    let event = if record.sent {
        "continuation_sent"
    } else {
        "continuation_skipped"
    };
    let recorded_cause = if record.auth_recovery {
        Cause::AuthRecovery
    } else {
        record.cause
    };
    let _ = append_restart_record(
        home,
        &json!({
            "at": now(),
            "event": event,
            "run": run_id(directory).unwrap_or("unknown"),
            "session_id": record.session,
            "cause": recorded_cause,
            "restart_cause": record.cause,
            "auth_recovery": record.auth_recovery,
            "auth_failed_at": record.auth_failed_at,
            "cron_recovery": record.cron_recovery,
            "continuation": if record.sent { "sent" } else { "skipped" },
            "reason": record.reason,
        }),
    );
}

fn open_restart_journal(home: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(".claudectl/server/restart-decisions.jsonl"))?;
    if !file.metadata()?.is_file() {
        bail!("restart journal is not a regular file");
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn journal_matches_active(file: &File, home: &Path) -> Result<bool> {
    let path = home.join(".claudectl/server/restart-decisions.jsonl");
    let path_metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if !path_metadata.file_type().is_file() {
        return Ok(false);
    }
    let file_metadata = file.metadata()?;
    Ok(file_metadata.dev() == path_metadata.dev() && file_metadata.ino() == path_metadata.ino())
}

/// A single O_APPEND write keeps concurrent records together without waiting
/// behind another session's advisory lock. Do not retry a partial append. A
/// record that follows a torn append starts on its own line. Returns the number
/// of bytes a short write left out.
fn write_restart_line(file: &mut File, record: &Value) -> Result<usize> {
    let mut line = Vec::new();
    if ends_without_newline(file)? {
        line.push(b'\n');
    }
    line.extend(serde_json::to_vec(record)?);
    line.push(b'\n');
    Ok(line.len() - file.write(&line)?)
}

fn ends_without_newline(file: &File) -> Result<bool> {
    let Some(last) = file.metadata()?.len().checked_sub(1) else {
        return Ok(false);
    };
    let mut byte = [0];
    file.read_exact_at(&mut byte, last)?;
    Ok(byte[0] != b'\n')
}

fn recovery_event(
    home: &Path,
    directory: &Path,
    session: Option<&str>,
    cause: Cause,
    event: RecoveryEvent,
) -> Result<()> {
    let failed = matches!(event, RecoveryEvent::Failed(..));
    let (mut event, metric, reason, revisions) = match event {
        RecoveryEvent::Forced(reason, revisions) => (
            "restart_forced",
            "claudectl_restart_forced_total",
            json!(reason),
            revisions,
        ),
        RecoveryEvent::Failed(reason, revisions) => (
            "recovery_failed",
            "claudectl_recovery_failed_total",
            json!(reason),
            revisions,
        ),
    };
    let mut route = Some("voice_inbox");
    let mut throttle_state_unavailable = false;
    if failed {
        let stored = stored_streak(directory);
        throttle_state_unavailable = stored.is_err();
        let streak = update_streak(directory, session, stored.ok(), StreakEvent::Failed);
        let write_failed = atomic(&directory.join("recovery-failures.json"), &streak).is_err();
        throttle_state_unavailable |= write_failed;
        if streak.count > 10 && !streak.count.is_multiple_of(10) {
            event = "recovery_metric";
            route = None;
        }
    }
    let stage = if failed {
        reason.clone()
    } else {
        json!("signal")
    };
    append_restart_record(
        home,
        &json!({
            "at":now(),"event":event,"run":run_id(directory)?,"session_id":session,
            "cause":cause,"reason":reason,"stage":stage,"route":route,
            "throttle_state_unavailable":throttle_state_unavailable,
            "held_revision":revisions.held,"cached_revision":revisions.cached,
            "current_revision":revisions.current,"held_expires_at":revisions.held_expires_at,
            "auth_failed_at":revisions.auth_failed_at,"child_pid":revisions.child_pid,
            "metric":{"name":metric,"value":1,"labels":{"cause":cause,"reason":reason,"stage":stage}},
        }),
    )
}

pub(super) fn recovery_failed(
    home: &Path,
    directory: &Path,
    session: Option<&str>,
    cause: Cause,
    stage: RecoveryFailure,
    revisions: Revisions,
) {
    // Telemetry failure must not disable token recovery or enter Claude's terminal.
    let _ = recovery_event(
        home,
        directory,
        session,
        cause,
        RecoveryEvent::Failed(stage, revisions),
    );
}

/// One relaunch preparation attempt. Any propagated error is counted at its current
/// stage; handing the child to its monitor completes preparation.
pub(super) struct RecoveryAttempt {
    home: PathBuf,
    directory: PathBuf,
    session: String,
    cause: Cause,
    stage: Option<RecoveryFailure>,
    revisions: Revisions,
}

impl RecoveryAttempt {
    pub(super) fn new(
        home: &Path,
        directory: &Path,
        session: &str,
        cause: Cause,
        revisions: Revisions,
    ) -> Self {
        Self {
            home: home.to_path_buf(),
            directory: directory.to_path_buf(),
            session: session.to_owned(),
            cause,
            stage: Some(RecoveryFailure::Teardown),
            revisions,
        }
    }

    pub(super) fn at(&mut self, stage: RecoveryFailure) {
        self.stage = Some(stage);
    }

    pub(super) fn disarm(&mut self) {
        self.stage = None;
    }
    pub(super) fn record_failure(&self, stage: RecoveryFailure) {
        recovery_failed(
            &self.home,
            &self.directory,
            Some(&self.session),
            self.cause,
            stage,
            self.revisions.clone(),
        );
    }
}

impl Drop for RecoveryAttempt {
    fn drop(&mut self) {
        if let Some(stage) = self.stage {
            self.record_failure(stage);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RestartState {
    #[default]
    Watching,
    Waiting {
        requested_at: Instant,
    },
    Ready {
        reason: Forced,
        requested_at: Option<Instant>,
    },
    Restarting,
}

enum RestartEvent {
    RenewalRequested(Instant),
    AuthFailed,
    Tick(Instant, Duration),
    Recovered,
    Signalled,
}

impl RestartState {
    fn requested_at(self) -> Option<Instant> {
        match self {
            Self::Waiting { requested_at } => Some(requested_at),
            Self::Ready { requested_at, .. } => requested_at,
            _ => None,
        }
    }

    fn transition(self, event: RestartEvent) -> Self {
        use RestartEvent::*;
        use RestartState::*;
        match (self, event) {
            (Restarting, _) | (_, Signalled) => Restarting,
            (state, AuthFailed) => Ready {
                reason: Forced::AuthRecovery,
                requested_at: state.requested_at(),
            },
            (
                Ready {
                    reason: Forced::AuthRecovery,
                    requested_at,
                },
                Recovered,
            ) => requested_at.map_or(Watching, |requested_at| Waiting { requested_at }),
            (
                Ready {
                    reason: Forced::AuthRecovery,
                    requested_at: None,
                },
                RenewalRequested(at),
            ) => Ready {
                reason: Forced::AuthRecovery,
                requested_at: Some(at),
            },
            (Watching, RenewalRequested(requested_at)) => Waiting { requested_at },
            (Waiting { requested_at }, Tick(at, maximum))
                if at.saturating_duration_since(requested_at) >= maximum =>
            {
                Ready {
                    reason: Forced::RenewalDeadline,
                    requested_at: Some(requested_at),
                }
            }
            (state, _) => state,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    RunningTurn,
    BackgroundTask,
    OpenProductionStep,
    QueuedHook,
    ExplicitHold,
    StaleHold,
    EvidenceUnknown,
    ExitIntentUnknown,
    QuietWindow,
    RestartPending,
    AuthNotFailed,
    CronCooldown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Deferred,
    Warn,
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Deferred {
    cause: Cause,
    reason: Reason,
    stage: Stage,
}

struct RecordedFailover {
    decision: Deferred,
    session: Option<String>,
    failed_at: i64,
}

struct ObservedQuiet {
    idle: super::renew::Idle,
    input_at: Option<std::time::SystemTime>,
    since: Instant,
    started_at: i64,
}

struct WeeklyLimit {
    session: String,
    failed_at: i64,
    until: i64,
}

const QUIET_WINDOW: Duration = Duration::from_secs(600);

/// Holds ordinary restart admission until the final evidence check and signal.
pub(super) struct Admission {
    _restart: Option<File>,
    _hook: Option<File>,
}

/// Let hooks that published intent before taking the locks finish their writes.
pub(super) fn teardown_admission(directory: &Path) -> Option<Admission> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        if let Ok(hook) = try_hook_admission(directory)
            && let Ok(restart) = try_admission(directory)
            && matches!(unfinished_hook(directory), Ok(false))
        {
            return Some(Admission {
                _restart: Some(restart),
                _hook: Some(hook),
            });
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn unfinished_hook(directory: &Path) -> Result<bool> {
    for entry in std::fs::read_dir(directory)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        // Native SessionEnd publishes its PID before the ordinary pending marker.
        let pid = name
            .strip_prefix("session-end-intent.")
            .or_else(|| name.strip_prefix("hook-pending."));
        if let Some(pid) = pid.and_then(|s| s.parse::<u32>().ok()).filter(|&p| p != 0)
            && process_live(pid)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Which part of a decision did not persist.
enum Unpersisted {
    /// This journal append failed and its outcome is uncertain.
    Journal(&'static str),
    /// Journal effects are settled; the status file (or run identity) failed.
    Status,
}

#[derive(Clone, Copy)]
struct LogFailure {
    at: i64,
    uncertain_event: Option<&'static str>,
}

struct PendingJournalMarker {
    file: File,
    record: Value,
}

/// One gate per live Claude child. All automatic restart callers cross `check`.
pub(super) struct Gate {
    directory: PathBuf,
    home: PathBuf,
    pid: u32,
    alias: String,
    last: Option<Deferred>,
    resumed: bool,
    pub(super) awaiting_session: bool,
    total: u64,
    recorded_stage: Option<Stage>,
    last_session: Option<String>,
    recorded_session: Option<String>,
    recorded_failover: Option<RecordedFailover>,
    /// Set when a decision was not fully persisted; admission stays closed until
    /// both the status file and the journal accept writes again.
    log_error: Option<LogFailure>,
    /// The journal handle whose recovery marker is written but not yet synced.
    unsynced_marker: Option<PendingJournalMarker>,
    /// The journal side of `last` is committed but its status write is not.
    status_stale: bool,
    unknown_evidence: bool,
    quiet: Option<ObservedQuiet>,
    weekly_limit: Option<WeeklyLimit>,
    login_lost: bool,
    terminal: Option<PathBuf>,
    production: ProductionEvidence,
    state: RestartState,
    last_hold_notice: Option<(i64, String, Instant)>,
    exit_intent_failed: bool,
    signal_order_failed: bool,
    revisions: Revisions,
    auth_wait: Option<(String, Instant)>,
    auth_ready: bool,
    auth_bgtask_wait: Option<(String, i64, Instant)>,
    auth_bgtask_grace: Duration,
    max_wait: Duration,
    cron_cooldown: Duration,
    last_cron_fire: Option<i64>,
    cron_activity: super::renew::CronActivity,
}

fn seconds_setting(name: &str, default: u64) -> Duration {
    Duration::from_secs(
        std::env::var(name)
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(default),
    )
}

impl Gate {
    pub(super) fn new(home: &Path, directory: &Path, pid: u32, alias: &str) -> Self {
        let max_wait = seconds_setting("CLAUDECTL_RESTART_MAX_WAIT_SECS", 600);
        let previous = private_read(&directory.join("restart-status.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        let resumed = previous.is_some();
        Self {
            directory: directory.to_path_buf(),
            home: home.to_path_buf(),
            pid,
            alias: alias.to_owned(),
            last: None,
            // The run directory survives a restart. Each child gets a new gate.
            resumed,
            awaiting_session: false,
            total: previous
                .and_then(|v| v["restart_deferred_total"].as_u64())
                .unwrap_or(0),
            recorded_stage: None,
            last_session: None,
            recorded_session: None,
            recorded_failover: None,
            log_error: None,
            unsynced_marker: None,
            status_stale: resumed,
            unknown_evidence: false,
            quiet: None,
            weekly_limit: None,
            login_lost: false,
            terminal: None,
            production: ProductionEvidence::default(),
            state: RestartState::Watching,
            last_hold_notice: None,
            exit_intent_failed: false,
            signal_order_failed: false,
            revisions: Revisions::default(),
            auth_wait: None,
            auth_ready: false,
            auth_bgtask_wait: None,
            auth_bgtask_grace: seconds_setting("CLAUDECTL_AUTH_RECOVERY_BGTASK_GRACE_SECS", 30)
                .min(max_wait),
            max_wait,
            cron_cooldown: seconds_setting("CLAUDECTL_RESTART_CRON_COOLDOWN_SECS", 120),
            last_cron_fire: None,
            cron_activity: super::renew::CronActivity::default(),
        }
    }

    pub(super) fn with_terminal(mut self, terminal: Option<PathBuf>) -> Self {
        self.terminal = terminal;
        self
    }

    /// Opaque revision IDs only; never credential values. Cached is the candidate
    /// before the latest read, and current is that read's server revision.
    pub(super) fn revisions(
        &mut self,
        held: &str,
        cached: Option<&str>,
        current: Option<&str>,
        held_expires_at: i64,
        auth_failed_at: Option<i64>,
    ) {
        self.revisions = Revisions {
            held: Some(held.into()),
            cached: cached.map(str::to_owned),
            current: current.map(str::to_owned),
            held_expires_at: Some(held_expires_at),
            auth_failed_at,
            child_pid: Some(self.pid),
        };
    }

    pub(super) fn failed(&self, idle: &super::renew::Idle, cause: Cause, stage: RecoveryFailure) {
        let _ = recovery_event(
            &self.home,
            &self.directory,
            idle.session.as_deref(),
            cause,
            RecoveryEvent::Failed(stage, self.revisions.clone()),
        );
    }

    pub(super) fn recovery_context(&self) -> Revisions {
        self.revisions.clone()
    }

    pub(super) fn request_at(&mut self, cause: Cause, at: Instant, held_expires_at: i64) {
        if cause == Cause::Failover {
            return;
        }
        if cause == Cause::AuthRecovery {
            self.state = self.state.transition(RestartEvent::AuthFailed);
            return;
        }
        // A cached successor is not a pending restart. Start the admission clock
        // only when the held grant enters its real expiry margin.
        if held_expires_at.saturating_sub(now()) > super::renew::EXPIRY_MARGIN_MS {
            self.state = RestartState::Watching;
            return;
        }
        self.state = self.state.transition(RestartEvent::RenewalRequested(at));
    }

    pub(super) fn recovered(&mut self) {
        self.state = self.state.transition(RestartEvent::Recovered);
        self.auth_wait = None;
        self.auth_bgtask_wait = None;
        self.auth_ready = false;
    }

    pub(super) fn forced(&self, cause: Cause) -> Option<Forced> {
        match (cause, self.state) {
            (Cause::AuthRecovery, _) if self.auth_ready => Some(Forced::AuthRecovery),
            (
                Cause::Renewal,
                RestartState::Ready {
                    reason: Forced::RenewalDeadline,
                    ..
                },
            ) => Some(Forced::RenewalDeadline),
            _ => None,
        }
    }

    fn blocked_by_hold(
        &mut self,
        hold: &Hold,
        idle: &super::renew::Idle,
        cause: Cause,
        at: Instant,
    ) {
        if self
            .last_hold_notice
            .as_ref()
            .is_some_and(|(created, reason, last)| {
                *created == hold.at
                    && *reason == hold.reason
                    && at.saturating_duration_since(*last) < QUIET_WINDOW
            })
        {
            return;
        }
        self.last_hold_notice = Some((hold.at, hold.reason.clone(), at));
        let _ = append_restart_record(
            &self.home,
            &json!({
                "at":now(),"event":"restart_blocked_by_hold","run":hold.run,
                "session_id":idle.session,"cause":cause,"reason":"explicit_hold","stage":"blocked",
                "held_revision":self.revisions.held,"cached_revision":self.revisions.cached,
                "current_revision":self.revisions.current,
                "route":"voice_inbox","hold":{"run":hold.run,"reason":hold.reason,"at":hold.at}
            }),
        );
    }

    fn exit_intent_unknown(
        &mut self,
        idle: &super::renew::Idle,
        cause: Cause,
        expires_at: i64,
        alert: bool,
    ) {
        if alert && !self.exit_intent_failed {
            self.failed(idle, cause, RecoveryFailure::SessionEndIntent);
            self.exit_intent_failed = true;
        }
        self.record(Some(Reason::ExitIntentUnknown), idle, cause, expires_at);
    }

    pub(super) fn signal_order_health(
        &mut self,
        usable: bool,
        idle: &super::renew::Idle,
        cause: Cause,
        expires_at: i64,
    ) {
        if !usable {
            if !self.signal_order_failed {
                self.failed(idle, cause, RecoveryFailure::SessionEndIntent);
            }
            self.record(Some(Reason::ExitIntentUnknown), idle, cause, expires_at);
        }
        self.signal_order_failed = !usable;
    }

    pub(super) fn signalled(&mut self, cause: Cause, session: Option<&str>) {
        if self.state == RestartState::Restarting {
            return;
        }
        if let Some(reason) = self.forced(cause) {
            let _ = recovery_event(
                &self.home,
                &self.directory,
                session,
                cause,
                RecoveryEvent::Forced(reason, self.revisions.clone()),
            );
        } else if cause == Cause::AuthRecovery
            && let Some((waiting, failed_at, _)) = &self.auth_bgtask_wait
            && Some(waiting.as_str()) == session
        {
            // The final ordinary check kept this wait only if the task was still live.
            let _ = append_restart_record(
                &self.home,
                &json!({"at":now(),"event":"restart_background_task_grace_elapsed",
                    "run":run_id(&self.directory).unwrap_or("unknown"),"session_id":session,
                    "cause":cause,"reason":Reason::BackgroundTask,"stage":"signal",
                    "auth_failed_at":failed_at,"grace_secs":self.auth_bgtask_grace.as_secs()}),
            );
        }
        self.state = self.state.transition(RestartEvent::Signalled);
    }

    pub(super) fn admit(
        &mut self,
        idle: &super::renew::Idle,
        cause: Cause,
        expires_at: i64,
    ) -> std::result::Result<Admission, ()> {
        if !self.check(idle, cause, expires_at) {
            return Err(());
        }
        if self.forced(cause).is_some() {
            return Ok(Admission {
                _restart: None,
                _hook: None,
            });
        }
        let hook = try_hook_admission(&self.directory).map_err(|error| {
            self.admission_failed(idle, cause, expires_at, &error);
        })?;
        let restart = try_admission(&self.directory).map_err(|error| {
            self.admission_failed(idle, cause, expires_at, &error);
        })?;
        Ok(Admission {
            _restart: Some(restart),
            _hook: Some(hook),
        })
    }

    /// Fresh workload evidence, with one diagnostic/counter per changed decision.
    /// Call once before provider reads and again under `admission` before SIGTERM.
    pub(super) fn check(
        &mut self,
        idle: &super::renew::Idle,
        cause: Cause,
        held_expires_at: i64,
    ) -> bool {
        self.check_at(idle, cause, held_expires_at, std::time::Instant::now())
    }

    pub(super) fn check_at(
        &mut self,
        idle: &super::renew::Idle,
        cause: Cause,
        held_expires_at: i64,
        observed_at: std::time::Instant,
    ) -> bool {
        self.check_at_mode(
            idle,
            cause,
            held_expires_at,
            observed_at,
            CheckMode::Restart,
        )
    }

    /// Read-only usage observation may cross quiet timing, never a workload veto.
    pub(super) fn can_confirm_limit(
        &mut self,
        idle: &super::renew::Idle,
        failed_at: i64,
        held_expires_at: i64,
    ) -> bool {
        if idle.limited.as_ref().is_none_or(|(session, at)| {
            idle.session.as_ref() != Some(session) || *at != failed_at || idle.since != Some(*at)
        }) {
            return false;
        }
        self.check_at_mode(
            idle,
            Cause::Failover,
            held_expires_at,
            Instant::now(),
            CheckMode::ObserveLimit,
        )
    }

    pub(super) fn confirm_weekly_limit(
        &mut self,
        idle: &super::renew::Idle,
        confirmation: &super::failover::Confirm,
    ) {
        let until = match confirmation {
            super::failover::Confirm::Limit { weekly_until } => *weekly_until,
            _ => None,
        };
        self.weekly_limit = idle.limited.as_ref().and_then(|(session, failed_at)| {
            until.map(|until| WeeklyLimit {
                session: session.clone(),
                failed_at: *failed_at,
                until,
            })
        });
    }

    pub(super) fn confirm_login_loss(&mut self, lost: bool) {
        self.login_lost = lost;
    }

    /// Whether a move could start now if the server confirmed the login loss. Call before
    /// the server reads: it applies the same vetoes as `check` after the confirmation.
    pub(super) fn can_confirm_login_loss(
        &mut self,
        idle: &super::renew::Idle,
        held_expires_at: i64,
    ) -> bool {
        let confirmed = std::mem::replace(&mut self.login_lost, true);
        let clear = self.check_at_mode(
            idle,
            Cause::Failover,
            held_expires_at,
            Instant::now(),
            CheckMode::ObserveLoginLoss,
        );
        self.login_lost = confirmed;
        clear
    }

    /// A dead token whose account needs a login cannot do any work here. Quiet timing
    /// protects nothing; holds and workload vetoes still apply.
    fn leaves_lost_login(&self, idle: &super::renew::Idle, cause: Cause, expires_at: i64) -> bool {
        cause == Cause::Failover
            && self.login_lost
            && (idle.auth_failed.is_some() || now() >= expires_at)
    }

    fn weekly_limit_matches(&self, idle: &super::renew::Idle, cause: Cause) -> bool {
        cause == Cause::Failover
            && self.weekly_limit.as_ref().is_some_and(|proof| {
                now() < proof.until
                    && idle.session.as_ref() == Some(&proof.session)
                    && idle.since == Some(proof.failed_at)
                    && idle.limited.as_ref().is_some_and(|(session, at)| {
                        *session == proof.session && *at == proof.failed_at
                    })
            })
    }

    pub(super) fn idle_gate(
        &self,
        inputs: &super::renew::Inputs<'_>,
        cause: Cause,
    ) -> std::result::Result<(), &'static str> {
        super::renew::idle_gate(&super::renew::Inputs {
            idle_after_ms: if self.weekly_limit_matches(inputs.idle, cause) {
                0
            } else {
                inputs.idle_after_ms
            },
            ..*inputs
        })
    }

    fn background_task_reason(
        &mut self,
        idle: &super::renew::Idle,
        cause: Cause,
        observed_at: Instant,
    ) -> Option<Reason> {
        let (Cause::AuthRecovery, Some(session), Some(failed_at)) =
            (cause, &idle.session, idle.auth_failed)
        else {
            return Some(Reason::BackgroundTask);
        };
        // Higher-priority vetoes do not sample tasks. Keep the first observation for this failure.
        let since = match &self.auth_bgtask_wait {
            Some((previous, at, since)) if previous == session && *at == failed_at => *since,
            _ => {
                self.auth_bgtask_wait = Some((session.clone(), failed_at, observed_at));
                observed_at
            }
        };
        (observed_at.saturating_duration_since(since) < self.auth_bgtask_grace)
            .then_some(Reason::BackgroundTask)
    }

    fn check_at_mode(
        &mut self,
        idle: &super::renew::Idle,
        cause: Cause,
        held_expires_at: i64,
        observed_at: std::time::Instant,
        mode: CheckMode,
    ) -> bool {
        if cause == Cause::AuthRecovery {
            if idle.auth_failed.is_none() {
                self.recovered();
                self.record(Some(Reason::AuthNotFailed), idle, cause, held_expires_at);
                return false;
            }
            if let Some(session) = &idle.session {
                if self
                    .auth_wait
                    .as_ref()
                    .is_none_or(|(previous, _)| previous != session)
                {
                    // Rejection must not extend a renewal request already in flight.
                    let requested_at = self
                        .state
                        .requested_at()
                        .map_or(observed_at, |at| at.min(observed_at));
                    self.auth_wait = Some((session.clone(), requested_at));
                }
                self.auth_ready = self.auth_wait.as_ref().is_some_and(|(_, at)| {
                    observed_at.saturating_duration_since(*at) >= self.max_wait
                });
            }
            self.state = self.state.transition(RestartEvent::AuthFailed);
        }
        self.state = self
            .state
            .transition(RestartEvent::Tick(observed_at, self.max_wait));
        match super::renew::session_end_intent(&self.directory, idle) {
            Ok(Some(_)) => {
                self.exit_intent_failed = false;
                return false;
            }
            Ok(None) => self.exit_intent_failed = false,
            Err(_) => {
                let urgent = cause != Cause::Renewal
                    || idle.auth_failed.is_some()
                    || held_expires_at.saturating_sub(now()) <= super::renew::EXPIRY_MARGIN_MS;
                self.exit_intent_unknown(idle, cause, held_expires_at, urgent);
                return false;
            }
        }
        self.last_cron_fire = idle
            .session
            .as_deref()
            .and_then(|session| self.cron_activity.last_fire(&self.directory, session));
        let skips_quiet =
            cause == Cause::AuthRecovery || self.leaves_lost_login(idle, cause, held_expires_at);
        // The monitor must be able to read usage during cooldown to establish
        // weekly evidence. Admission requires proof for this same failed turn.
        let in_cron_cooldown = !skips_quiet
            && !self.cron_cooldown.is_zero()
            && self.last_cron_fire.is_some_and(|at| {
                now().saturating_sub(at)
                    < i64::try_from(self.cron_cooldown.as_millis()).unwrap_or(i64::MAX)
            })
            && !self.weekly_limit_matches(idle, cause);
        if in_cron_cooldown && mode != CheckMode::ObserveLimit {
            self.quiet = None;
            self.record(Some(Reason::CronCooldown), idle, cause, held_expires_at);
            return false;
        }
        if self.forced(cause).is_some() {
            if idle.session.is_none() || idle.ended.is_some() {
                return false;
            }
            match read_hold(&self.home, &self.directory) {
                Ok(Some(hold)) => {
                    self.record(Some(Reason::ExplicitHold), idle, cause, held_expires_at);
                    self.blocked_by_hold(&hold, idle, cause, observed_at);
                    return false;
                }
                Ok(None) => self.last_hold_notice = None,
                Err(_) => {
                    self.record(Some(Reason::EvidenceUnknown), idle, cause, held_expires_at);
                    return false;
                }
            }
            // Diagnostics are best effort here; unavailable evidence must not strand a
            // dead session. Session lifecycle still belongs to the user.
            self.record(None, idle, cause, held_expires_at);
            return true;
        }
        if !self.recover_log(idle, held_expires_at) {
            return false;
        }
        let input_at = self
            .terminal
            .as_ref()
            .map(|path| std::fs::metadata(path).and_then(|metadata| metadata.accessed()))
            .transpose();
        let hook_failed = !matches!(
            std::fs::symlink_metadata(self.directory.join("hook-error")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        );
        let held = hold_reason(&self.home, &self.directory);
        let pending = hook_pending(&self.directory, process_live);
        let pending_reason = match pending {
            Ok(Some(_)) => Some(Reason::QueuedHook),
            Ok(None) => None,
            Err(_) => Some(Reason::EvidenceUnknown),
        };
        let reason = if self.unknown_evidence || input_at.is_err() || hook_failed {
            Some(Reason::EvidenceUnknown)
        } else if pending_reason.is_some() {
            pending_reason
        } else if let Ok(Some(reason)) = held {
            Some(reason)
        } else if held.is_err() || idle.ended.is_some() {
            Some(Reason::EvidenceUnknown)
        } else {
            match self.production.check(&self.home) {
                Ok(true) => Some(Reason::OpenProductionStep),
                Err(_) => Some(Reason::EvidenceUnknown),
                Ok(false) if idle.session.is_none() => {
                    if self.resumed
                        && self.awaiting_session
                        && cause == Cause::Renewal
                        && idle.auth_failed.is_none()
                        && held_expires_at.saturating_sub(now()) > super::renew::EXPIRY_MARGIN_MS
                    {
                        self.quiet = None;
                        self.record(None, idle, cause, held_expires_at);
                        return false;
                    }
                    Some(Reason::EvidenceUnknown)
                }
                Ok(false) if idle.since.is_none() => Some(Reason::RunningTurn),
                Ok(false) => match live_task(self.pid) {
                    Ok(true) => self.background_task_reason(idle, cause, observed_at),
                    Ok(false) => {
                        self.auth_bgtask_wait = None;
                        None
                    }
                    Err(_) => Some(Reason::EvidenceUnknown),
                },
            }
        };
        let terminal_quiet = input_at.as_ref().is_ok_and(|input| {
            input.is_none_or(|at| at.elapsed().unwrap_or_default() >= QUIET_WINDOW)
        });
        if in_cron_cooldown {
            // Only a read-only limit check can reach this point during cooldown.
            // Preserve the restart's quiet clock and its recorded deferral.
            return reason.is_none() && terminal_quiet;
        }
        let reason = if reason.is_some() {
            self.quiet = None;
            reason
        } else if skips_quiet {
            if mode != CheckMode::Restart {
                // Keep the current status until account evidence admits a restart.
                return self.refresh_status(idle, held_expires_at);
            }
            // The held credential was rejected, or it expired and needs a new login.
            None
        } else {
            let input_at = input_at.expect("terminal evidence was checked");
            if mode != CheckMode::Restart && terminal_quiet {
                // Keep the current deferred status until account evidence admits a restart.
                return self.refresh_status(idle, held_expires_at);
            }
            let changed = self
                .quiet
                .as_ref()
                .is_none_or(|previous| previous.idle != *idle || previous.input_at != input_at);
            if changed {
                self.quiet = Some(ObservedQuiet {
                    idle: idle.clone(),
                    input_at,
                    since: observed_at,
                    started_at: now(),
                });
            }
            let quiet = self.quiet.as_ref().expect("quiet clock initialized");
            ((!self.weekly_limit_matches(idle, cause)
                && observed_at.saturating_duration_since(quiet.since) < QUIET_WINDOW)
                || !terminal_quiet)
                .then_some(Reason::QuietWindow)
        };
        // Workload observations do not close all inputs. A hook can still be
        // invisible or arrive between this sample and SIGTERM.
        let admitted = reason.is_none();
        // Quiet eligibility does not mean a token read, budget or account choice
        // will succeed. Keep expiry attention until this child actually exits.
        let diagnostic = reason.or_else(|| {
            (held_expires_at.saturating_sub(now()) <= super::renew::EXPIRY_MARGIN_MS
                || idle.auth_failed.is_some())
            .then_some(Reason::RestartPending)
        });
        let recorded = self.record(diagnostic, idle, cause, held_expires_at);
        admitted && recorded
    }

    pub(super) fn unknown(&mut self, idle: &super::renew::Idle, cause: Cause, expires_at: i64) {
        self.unknown_evidence = true;
        self.record(Some(Reason::EvidenceUnknown), idle, cause, expires_at);
    }

    fn admission_failed(
        &mut self,
        idle: &super::renew::Idle,
        cause: Cause,
        expires_at: i64,
        error: &anyhow::Error,
    ) {
        if error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
        {
            self.quiet = None;
            self.record(Some(Reason::QueuedHook), idle, cause, expires_at);
        } else {
            self.unknown(idle, cause, expires_at);
        }
    }

    fn record(
        &mut self,
        reason: Option<Reason>,
        idle: &super::renew::Idle,
        cause: Cause,
        held_expires_at: i64,
    ) -> bool {
        if !self.recover_log(idle, held_expires_at) {
            return false;
        }
        let at = now();
        let decision = reason.map(|reason| Deferred {
            cause,
            reason,
            stage: if at >= held_expires_at
                || idle.auth_failed.is_some()
                || reason == Reason::StaleHold
            {
                Stage::Blocked
            } else if held_expires_at - at <= super::renew::EXPIRY_MARGIN_MS {
                Stage::Warn
            } else {
                Stage::Deferred
            },
        });
        // Retire the previous child's pending status. Routine activity still
        // vetoes a restart but cannot defer a renewal that is not due.
        use Reason::{BackgroundTask, CronCooldown, QueuedHook, QuietWindow, RunningTurn};
        let routine = matches!(
            reason,
            Some(QuietWindow | RunningTurn | BackgroundTask | CronCooldown | QueuedHook)
        );
        let decision = decision.filter(|d| {
            !(self.resumed
                && routine
                && idle.session.is_some()
                && cause == Cause::Renewal
                && d.stage == Stage::Deferred
                && (self.recorded_stage != Some(d.stage) || self.recorded_session != idle.session))
        });
        self.persist(decision, idle, held_expires_at, at)
    }

    /// Recovery leaves the error status on disk until a decision is published.
    /// Observation-only checks publish none, so restore the last journaled one.
    fn refresh_status(&mut self, idle: &super::renew::Idle, expires_at: i64) -> bool {
        // After a session change the last decision does not describe this session.
        // The next restart check publishes one; failing closed here could stall
        // the account reads that lead to it.
        if !self.status_stale || self.last_session.as_deref() != idle.session.as_deref() {
            return true;
        }
        self.persist(self.last, idle, expires_at, now())
    }

    fn persist(
        &mut self,
        decision: Option<Deferred>,
        idle: &super::renew::Idle,
        held_expires_at: i64,
        at: i64,
    ) -> bool {
        if let Err(failure) = self.publish(decision, idle, held_expires_at, at) {
            self.log_error = Some(LogFailure {
                at,
                uncertain_event: match failure {
                    Unpersisted::Journal(event) => Some(event),
                    Unpersisted::Status => None,
                },
            });
            // Workload is not sampled while persistence is broken, so the gap
            // cannot count toward a quiet window.
            self.quiet = None;
            // An uncertain journal write must not be retried and counted twice.
            let _ = self.retry_error_status(idle, held_expires_at);
            return false;
        }
        true
    }

    /// Fail closed until both stores accept writes again. The error status goes
    /// first; only then does one marker append probe the journal, so storage that
    /// is still full adds no journal rows. The marker clears the latch, and the
    /// caller's live decision then replaces the error status.
    fn recover_log(&mut self, idle: &super::renew::Idle, expires_at: i64) -> bool {
        let Some(failure) = self.log_error else {
            return true;
        };
        if self.retry_error_status(idle, expires_at).is_err() {
            return false;
        }
        // publish cannot succeed without a run identity, so recovering here
        // would only re-latch and append another marker on every check.
        let Ok(run) = run_id(&self.directory) else {
            return false;
        };
        // The named journal must accept appends again, even when only the sync
        // of an earlier marker is pending on its old handle.
        let pending = match self.unsynced_marker.take() {
            Some(pending) => pending,
            None => {
                let Ok(mut journal) = open_restart_journal(&self.home) else {
                    return false;
                };
                let uncertain = failure.uncertain_event.unwrap_or("none");
                let marker = json!({
                    "at":now(),"event":"restart_journal_recovered",
                    "run":run,"session_id":idle.session,
                    "failed_at":failure.at,"uncertain_event":failure.uncertain_event,
                    "restart_deferred_total":self.total,"child_pid":self.pid,
                    "metric":{"name":"claudectl_restart_journal_recovered_total","value":1,
                        "labels":{"uncertain_event":uncertain}},
                });
                match write_restart_line(&mut journal, &marker) {
                    // Missing only its newline, the row is complete. The next record
                    // starts on a fresh line, so writing it again would count it twice.
                    Ok(0 | 1) => PendingJournalMarker {
                        file: journal,
                        record: marker,
                    },
                    _ => return false,
                }
            }
        };
        let synced = pending.file.sync_data().is_ok();
        let still_active = journal_matches_active(&pending.file, &self.home).unwrap_or(false);
        if synced && still_active {
            self.unsynced_marker = None;
            self.log_error = None;
            self.status_stale = true;
            return true;
        }
        if still_active {
            self.unsynced_marker = Some(pending);
            return false;
        }

        // The old descriptor was unlinked or replaced. Reopen the active path and
        // deliver the same marker there before clearing the persistence latch.
        let Ok(mut journal) = open_restart_journal(&self.home) else {
            self.unsynced_marker = Some(pending);
            return false;
        };
        if !journal_matches_active(&journal, &self.home).unwrap_or(false) {
            self.unsynced_marker = Some(pending);
            return false;
        }
        let record = pending.record.clone();
        match write_restart_line(&mut journal, &record) {
            Ok(0 | 1) => {}
            _ => {
                self.unsynced_marker = Some(pending);
                return false;
            }
        }
        if journal.sync_data().is_err() {
            self.unsynced_marker = Some(PendingJournalMarker {
                file: journal,
                record,
            });
            return false;
        }
        if !journal_matches_active(&journal, &self.home).unwrap_or(false) {
            self.unsynced_marker = Some(PendingJournalMarker {
                file: journal,
                record,
            });
            return false;
        }
        self.unsynced_marker = None;
        self.log_error = None;
        self.status_stale = true;
        true
    }

    fn retry_error_status(&self, idle: &super::renew::Idle, expires_at: i64) -> Result<()> {
        // The journal append and counter are intentionally never retried after
        // uncertain persistence. Status is independent and may recover later.
        atomic(
            &self.directory.join("restart-status.json"),
            &json!({
                "at":now(),"session_id":idle.session.as_deref(),"run":run_id(&self.directory).unwrap_or("unknown"),
                "alias":self.alias,"expires_at":expires_at,"deferred":true,
                "reason":"evidence_unknown","stage":"blocked","attention_required":true,
                "restart_deferred_total":self.total,
            }),
        )
    }

    fn publish(
        &mut self,
        decision: Option<Deferred>,
        idle: &super::renew::Idle,
        expires_at: i64,
        at: i64,
    ) -> std::result::Result<(), Unpersisted> {
        let session = idle.session.as_deref();
        let failover_changed = decision.is_some_and(|decision| {
            decision.cause == Cause::Failover
                && idle.limited.as_ref().is_some_and(|(_, failed_at)| {
                    self.recorded_failover.as_ref().is_none_or(|previous| {
                        previous.decision != decision
                            || previous.session.as_deref() != session
                            || previous.failed_at != *failed_at
                    })
                })
        });
        let journaled =
            self.last == decision && self.last_session.as_deref() == session && !failover_changed;
        if journaled && !self.status_stale {
            return Ok(());
        }
        let run = run_id(&self.directory)
            .map_err(|_| Unpersisted::Status)?
            .to_owned();
        let activity = json!({
            "idle_since":idle.since,
            "last_cron_fire_at":self.last_cron_fire,
            "limit_failed_at":idle.limited.as_ref().map(|(_, at)| *at),
            "quiet_since":self.quiet.as_ref().map(|quiet| quiet.started_at),
            "terminal_input_at":self.quiet.as_ref().and_then(|quiet| quiet.input_at)
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok()),
        });
        if !journaled {
            // The journal side commits before status. It advances even when the append
            // is uncertain, so a status retry or a later recovery never repeats it.
            self.status_stale = true;
            let appended = self.journal_transition(
                decision,
                idle,
                &run,
                &activity,
                expires_at,
                at,
                failover_changed,
            );
            self.last = decision;
            self.last_session = session.map(str::to_owned);
            if decision.is_none() {
                self.recorded_stage = None;
                self.recorded_session = None;
                self.recorded_failover = None;
            }
            appended?;
        }
        let mut status = json!({"at":at,"session_id":session,"run":run,"alias":self.alias,
            "expires_at":expires_at,"deferred":decision.is_some(),
            "activity":activity,
            "restart_deferred_total":self.total});
        if let Some(d) = decision {
            status["cause"] = json!(d.cause);
            status["reason"] = json!(d.reason);
            status["stage"] = json!(d.stage);
            status["attention_required"] = json!(d.stage != Stage::Deferred);
        }
        atomic(&self.directory.join("restart-status.json"), &status)
            .map_err(|_| Unpersisted::Status)?;
        self.status_stale = false;
        Ok(())
    }

    /// Appends at most one journal row for a changed decision. A failed append is
    /// uncertain: its transition still counts as recorded, but `total` only grows
    /// after a confirmed `restart_deferred` append.
    #[allow(clippy::too_many_arguments)]
    fn journal_transition(
        &mut self,
        decision: Option<Deferred>,
        idle: &super::renew::Idle,
        run: &str,
        activity: &Value,
        expires_at: i64,
        at: i64,
        failover_changed: bool,
    ) -> std::result::Result<(), Unpersisted> {
        let Some(d) = decision else {
            return Ok(());
        };
        let session = idle.session.as_deref();
        let skipped = || {
            json!({
                "at":at,"event":"restart_skipped","session_id":session,"run":run,
                "cause":d.cause,"reason":d.reason,"stage":d.stage,"activity":activity,
                "expires_at":expires_at,"auth_failed_at":self.revisions.auth_failed_at,
            })
        };
        if d.reason == Reason::AuthNotFailed {
            return append_restart_record(&self.home, &skipped())
                .map_err(|_| Unpersisted::Journal("restart_skipped"));
        }
        if self.recorded_stage != Some(d.stage)
            || self.recorded_session.as_deref() != session
            || failover_changed
        {
            let record = json!({"at":at,"event":"restart_deferred","session_id":session,
            "run":run,"cause":d.cause,"reason":d.reason,"stage":d.stage,
            "activity":activity,
            "expires_at":expires_at,
            "held_revision":self.revisions.held,"cached_revision":self.revisions.cached,
            "current_revision":self.revisions.current,
            "auth_failed_at":self.revisions.auth_failed_at,"child_pid":self.revisions.child_pid,
            "metric":{"name":"claudectl_restart_deferred_total","value":1,
                "labels":{"cause":d.cause,"reason":d.reason,"stage":d.stage}}});
            let appended = append_restart_record(&self.home, &record);
            self.recorded_stage = Some(d.stage);
            self.recorded_session = session.map(str::to_owned);
            if d.cause == Cause::Failover
                && let Some((_, failed_at)) = idle.limited.as_ref()
            {
                self.recorded_failover = Some(RecordedFailover {
                    decision: d,
                    session: session.map(str::to_owned),
                    failed_at: *failed_at,
                });
            }
            appended.map_err(|_| Unpersisted::Journal("restart_deferred"))?;
            self.total += 1;
        } else if self
            .last
            .is_some_and(|previous| previous.reason != d.reason)
        {
            // A changed skip reason is useful evidence, not another deferral count.
            append_restart_record(&self.home, &skipped())
                .map_err(|_| Unpersisted::Journal("restart_skipped"))?;
        }
        Ok(())
    }
}

/// An explicit production hold prevents every restart until it is ended.
#[derive(clap::Subcommand)]
pub enum HoldCommand {
    /// Hold this run until hold end, including auth recovery and token expiry
    Start {
        /// Ticket and production step; kept locally, never a metric label
        #[arg(long)]
        reason: String,
    },
    /// End this run's hold explicitly; stale holds are never cleared automatically
    End {
        /// Explicit run ID for a stale hold after its wrapper exited
        #[arg(long)]
        run: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
struct Hold {
    run: String,
    reason: String,
    owner_pid: u32,
    owner_started: String,
    at: i64,
    alias: String,
}

fn run_id(directory: &Path) -> Result<&str> {
    let name = directory
        .file_name()
        .and_then(|n| n.to_str())
        .context("missing server run identity")?;
    if !name.starts_with("run-")
        || name.len() <= 4
        || name.len() > 128
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        bail!("invalid server run identity");
    }
    Ok(name)
}

fn bound_directory(paths: &Paths) -> Result<PathBuf> {
    let marker = std::env::var_os(super::session::SERVER_RUN_ENV)
        .context("hold requires a server-run child (CLAUDECTL_SERVER_RUN is absent)")?;
    let directory = PathBuf::from(marker).canonicalize()?;
    let sessions = root(paths).join("sessions").canonicalize()?;
    if directory.parent() != Some(sessions.as_path()) {
        bail!("not this user's server run");
    }
    run_id(&directory)?;
    Ok(directory)
}

fn hold_path(home: &Path, directory: &Path) -> Result<PathBuf> {
    Ok(home
        .join(".claudectl/server/holds")
        .join(format!("{}.json", run_id(directory)?)))
}

fn process_start(pid: u32) -> Result<String> {
    let result = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .output()?;
    let value = std::str::from_utf8(&result.stdout)?.trim();
    if !result.status.success() || value.is_empty() {
        bail!("hold owner is no longer live");
    }
    Ok(value.to_owned())
}

fn read_hold(home: &Path, directory: &Path) -> Result<Option<Hold>> {
    let path = hold_path(home, directory)?;
    match private_read(&path) {
        Ok(bytes) => {
            let hold: Hold = serde_json::from_slice(&bytes)?;
            if hold.run != run_id(directory)? {
                bail!("hold run identity mismatch");
            }
            Ok(Some(hold))
        }
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn hold_reason(home: &Path, directory: &Path) -> Result<Option<Reason>> {
    let Some(hold) = read_hold(home, directory)? else {
        return Ok(None);
    };
    Ok(Some(
        if process_start(hold.owner_pid).is_ok_and(|start| start == hold.owner_started) {
            Reason::ExplicitHold
        } else {
            Reason::StaleHold
        },
    ))
}

fn hook_pending(directory: &Path, is_live: impl Fn(u32) -> Result<bool>) -> Result<Option<u32>> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(pid) = name
            .strip_prefix("hook-pending.")
            .and_then(|pid| pid.parse::<u32>().ok())
            .filter(|pid| *pid != 0)
        else {
            continue;
        };
        let bytes = match private_read(&path) {
            Ok(bytes) => bytes,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        let saved = serde_json::from_slice::<Value>(&bytes)?["pid"]
            .as_u64()
            .context("hook pending PID unavailable")?;
        let saved = u32::try_from(saved).context("hook pending PID invalid")?;
        if saved != pid {
            bail!("hook pending PID does not match its owner file");
        }
        if is_live(pid)? {
            return Ok(Some(pid));
        }
        // A hook can remove its marker and exit between the read and this cleanup.
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error.into());
        }
    }
    Ok(None)
}

fn process_live(pid: u32) -> Result<bool> {
    match unsafe { libc::kill(pid as libc::pid_t, 0) } {
        0 => Ok(true),
        -1 => match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => Ok(false),
            Some(libc::EPERM) => Ok(true),
            _ => bail!("could not inspect hook process"),
        },
        _ => bail!("could not inspect hook process"),
    }
}

/// Per-child source history. Keep only fingerprints and open state, never source text.
#[derive(Default)]
struct ProductionEvidence {
    sources: BTreeMap<PathBuf, Option<MarkerSnapshot>>,
}

struct MarkerSnapshot {
    length: usize,
    digest: [u8; 32],
    open: bool,
}

impl ProductionEvidence {
    fn check(&mut self, home: &Path) -> Result<bool> {
        let goal = std::env::var_os("LANE_GOAL_FILE")
            .or_else(|| std::env::var_os("SAW_GOAL_FILE"))
            .map(PathBuf::from);
        self.for_environment(
            home,
            goal,
            std::env::var_os("HERDR_TAB_ID"),
            std::env::var_os("HERDR_PANE_ID"),
        )
    }

    fn for_environment(
        &mut self,
        home: &Path,
        goal: Option<PathBuf>,
        tab: Option<std::ffi::OsString>,
        pane: Option<std::ffi::OsString>,
    ) -> Result<bool> {
        let supplied = tab.is_some() || pane.is_some();
        let lane = [tab, pane].into_iter().flatten().find_map(|value| {
            let value = value.into_string().ok()?;
            let lane = value.trim();
            let usable = lane.chars().any(|c| c.is_ascii_alphanumeric())
                && lane
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || ":_-./".contains(c))
                && lane_token(lane) == lane;
            usable.then(|| lane.to_owned())
        });
        if supplied && lane.is_none() {
            bail!("usable lane identity unavailable for production markers");
        }
        self.for_lane(home, goal, lane)
    }

    fn for_lane(
        &mut self,
        home: &Path,
        goal: Option<PathBuf>,
        lane: Option<String>,
    ) -> Result<bool> {
        // Standalone sessions do not consume machine-wide lane outboxes.
        if goal.is_none() && lane.is_none() {
            return Ok(false);
        }
        let lane = lane.context("lane identity unavailable for production markers")?;
        let mut sources = goal.into_iter().collect::<Vec<_>>();
        for path in &sources {
            self.sources.entry(path.clone()).or_default();
        }
        let root = home.join("Code/.fleet/voice-between");
        for name in ["agents-cases-outbox.md", "slack-outbox.md"] {
            let path = root.join(name);
            match std::fs::symlink_metadata(&path) {
                Ok(_) => {
                    self.sources.entry(path.clone()).or_default();
                    sources.push(path);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    self.sources.entry(path).or_default();
                    return Err(error.into());
                }
            }
        }
        // Once observed, a source cannot silently become optional again.
        sources.extend(self.sources.keys().cloned());
        sources.sort();
        sources.dedup();
        let mut open = false;
        for path in sources {
            let text = std::fs::read_to_string(&path)?;
            if let Some(Some(previous)) = self.sources.get(&path) {
                let same_prefix = text
                    .as_bytes()
                    .get(..previous.length)
                    .is_some_and(|prefix| {
                        let digest: [u8; 32] = Sha256::digest(prefix).into();
                        digest == previous.digest
                    });
                if previous.open && !same_prefix {
                    // Do not replace this checkpoint: another poll must not accept
                    // rewritten or truncated evidence as proof of completion.
                    bail!("open production marker history was replaced");
                }
            }
            let source_open = production_markers(&lane, std::slice::from_ref(&text));
            self.sources.insert(
                path,
                Some(MarkerSnapshot {
                    length: text.len(),
                    digest: Sha256::digest(text.as_bytes()).into(),
                    open: source_open,
                }),
            );
            open |= source_open;
        }
        Ok(open)
    }
}

#[cfg(test)]
fn production_step_with_lane(
    home: &Path,
    goal: Option<PathBuf>,
    lane: Option<String>,
) -> Result<bool> {
    ProductionEvidence::default().for_lane(home, goal, lane)
}

#[cfg(test)]
fn production_markers_from_paths(lane: &str, sources: &[PathBuf]) -> Result<bool> {
    let mut texts = Vec::new();
    for path in sources {
        texts.push(std::fs::read_to_string(path)?);
    }
    Ok(production_markers(lane, &texts))
}

fn production_markers(lane: &str, texts: &[String]) -> bool {
    // File order is not event order. A DONE in another source cannot prove
    // that this source's current production step completed.
    texts.iter().any(|text| {
        let mut open = HashSet::new();
        for line in text.lines() {
            if !line_has_lane(line, lane) {
                continue;
            }
            let Some(key) = marker_key(line) else {
                continue;
            };
            if line.contains("[starting]") || line.contains("STARTING NOW") {
                open.insert(key);
            } else if line.contains("[done]") || line.contains("DONE") {
                open.remove(&key);
            }
        }
        !open.is_empty()
    })
}

fn lane_token(word: &str) -> &str {
    word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != ':' && c != '_' && c != '-')
}

fn line_has_lane(line: &str, lane: &str) -> bool {
    line.split_whitespace().any(|word| lane_token(word) == lane)
}

fn marker_key(line: &str) -> Option<String> {
    let words: Vec<_> = line.split_whitespace().collect();
    let ticket = words.iter().position(|word| {
        let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
        let Some((prefix, suffix)) = word.split_once('-') else {
            return false;
        };
        !prefix.is_empty()
            && prefix.chars().any(|c| c.is_ascii_alphabetic())
            && !suffix.is_empty()
            && suffix.chars().all(|c| c.is_ascii_digit())
    })?;
    Some(
        words[ticket..]
            .iter()
            .map(|word| word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-'))
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase(),
    )
}

/// Local only. A hold is keyed by the inherited run identity, never by goal/outbox prose.
pub fn hold(paths: &Paths, command: HoldCommand) -> Result<()> {
    match command {
        HoldCommand::Start { reason } => {
            if reason.trim().is_empty()
                || reason.len() > 256
                || reason.chars().any(char::is_control)
            {
                bail!("hold reason must be 1..256 bytes without control characters");
            }
            let directory = bound_directory(paths)?;
            let _admission = admission(&directory)?;
            let owner = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(directory.join("owner.lock"))?;
            if !matches!(owner.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
                bail!("server run is no longer owned");
            }
            let status: Value =
                serde_json::from_slice(&private_read(&directory.join("session.json"))?)?;
            if status["restart_gate_version"] != 1 {
                bail!(
                    "this server wrapper does not support holds; do not start the production step"
                );
            }
            if status["renewal"] == "renewing" {
                bail!("server run is already restarting; hold was not started");
            }
            if let Some(existing) = read_hold(&paths.home, &directory)? {
                if existing.reason != reason {
                    bail!("this run already holds another step; end it explicitly first");
                }
                println!("hold already active for {}", existing.run);
                return Ok(());
            }
            // Bash tool shells are short-lived. The wrapper owns the run and its hold.
            let pid = status["pid"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .context("run owner unavailable")?;
            let hold = Hold {
                run: run_id(&directory)?.into(),
                reason,
                owner_pid: pid,
                owner_started: process_start(pid)?,
                at: now(),
                alias: status["alias"]
                    .as_str()
                    .context("run alias unavailable")?
                    .into(),
            };
            atomic(&hold_path(&paths.home, &directory)?, &hold)?;
            println!("hold started for {}", hold.run);
        }
        HoldCommand::End { run } => {
            let explicit_run = run.is_some();
            let directory = match run {
                Some(run) => {
                    let leaf = Path::new(&run);
                    if leaf.components().count() != 1 {
                        bail!("expected one server run ID");
                    }
                    run_id(leaf)?;
                    root(paths).join("sessions").join(run)
                }
                None => bound_directory(paths)?,
            };
            if explicit_run && owner_live(&directory) {
                bail!("cannot end a live server-run hold by ID; end it from that run");
            }
            let _admission = if directory.exists() {
                Some(admission(&directory)?)
            } else {
                None
            };
            let path = hold_path(&paths.home, &directory)?;
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                    std::fs::remove_file(&path)?;
                    File::open(path.parent().context("hold directory unavailable")?)?.sync_all()?;
                }
                Ok(_) => bail!("hold is not a regular file; explicit repair required"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            println!("hold ended for {}", run_id(&directory)?);
        }
    }
    Ok(())
}

/// A completed Stop covers earlier deferrals for the same identified session.
fn completed_stop_covers(directory: &Path, status: &Value) -> Result<bool> {
    let Some(at) = status["at"].as_i64() else {
        return Ok(false);
    };
    let Some(status_id) = status["session_id"].as_str().filter(|id| !id.is_empty()) else {
        return Ok(false);
    };
    // Inspect every receipt: one unreadable record makes the evidence uncertain.
    let mut covered = false;
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.as_bytes().starts_with(b"session-end-intent.done.") {
            continue;
        }
        let receipt: Value = serde_json::from_slice(&private_read(&entry.path())?)?;
        let ended_at = receipt["at"].as_i64().context("invalid SessionEnd time")?;
        let session = receipt
            .get("session_id")
            .context("missing SessionEnd session_id")?;
        anyhow::ensure!(
            session.is_null() || session.is_string(),
            "invalid SessionEnd session_id"
        );
        // The native hook omits owned_shutdown on a clean stop.
        let stop = match receipt.get("owned_shutdown") {
            None => true,
            Some(v) => !v.as_bool().context("invalid owned_shutdown flag")?,
        };
        covered |= stop && ended_at >= at && session.as_str() == Some(status_id);
    }
    Ok(covered)
}

/// Current deferred sessions, including holds retained after wrapper/process exit.
pub fn deferred_sessions(paths: &Paths) -> Result<Vec<Value>> {
    let mut rows = BTreeMap::new();
    let mut ended = BTreeMap::new();
    let sessions = root(paths).join("sessions");
    match std::fs::read_dir(&sessions) {
        Ok(entries) => {
            for entry in entries {
                let directory = entry?.path();
                if run_id(&directory).is_err() {
                    continue;
                }
                let file = directory.join("restart-status.json");
                match private_read(&file)
                    .and_then(|bytes| Ok(serde_json::from_slice::<Value>(&bytes)?))
                {
                    Ok(value) => {
                        if value["deferred"] == true {
                            let live = owner_live(&directory);
                            let value = if live {
                                value
                            } else if completed_stop_covers(&directory, &value).unwrap_or(false) {
                                // Only an independent hold still needs this run's diagnostics.
                                ended.insert(run_id(&directory)?.to_owned(), value);
                                continue;
                            } else {
                                let mut stale = value;
                                stale["reason"] = "stale_run".into();
                                stale["stage"] = "blocked".into();
                                stale["attention_required"] = true.into();
                                stale
                            };
                            rows.insert(run_id(&directory)?.to_owned(), value);
                        }
                    }
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {}
                    Err(_) => {
                        rows.insert(
                            run_id(&directory)?.to_owned(),
                            unknown_status(run_id(&directory)?),
                        );
                    }
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    match std::fs::read_dir(root(paths).join("holds")) {
        Ok(entries) => {
            for entry in entries {
                let path = entry?.path();
                if path.extension().is_none_or(|e| e != "json") {
                    continue;
                }
                let Some(run) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let directory = sessions.join(run);
                if run_id(&directory).is_err() {
                    continue;
                }
                let hold = match read_hold(&paths.home, &directory) {
                    Ok(Some(hold)) => hold,
                    Ok(None) => continue,
                    Err(_) => {
                        rows.insert(run.into(), unknown_status(run));
                        continue;
                    }
                };
                let stale = !directory.exists()
                    || !process_start(hold.owner_pid)
                        .is_ok_and(|start| start == hold.owner_started);
                let row = rows.entry(run.into()).or_insert_with(|| {
                    let mut row = ended
                        .remove(run)
                        .unwrap_or_else(|| json!({"run":run,"alias":hold.alias,"deferred":true}));
                    row["reason"] = "explicit_hold".into();
                    row["stage"] = "deferred".into();
                    if let Some(attention) = row.get_mut("attention_required") {
                        *attention = false.into();
                    }
                    row
                });
                if stale {
                    row["reason"] = "stale_hold".into();
                    row["stage"] = "blocked".into();
                    row["attention_required"] = true.into();
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(rows.into_values().collect())
}

fn unknown_status(run: &str) -> Value {
    json!({"run":run,"deferred":true,"reason":"evidence_unknown","stage":"blocked",
        "attention_required":true})
}

fn owner_live(directory: &Path) -> bool {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("owner.lock"))
    else {
        return false;
    };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// The inherited server run's status, without a network read.
pub fn current_line(paths: &Paths) -> Option<String> {
    std::env::var_os(super::session::SERVER_RUN_ENV)?;
    let directory = match bound_directory(paths) {
        Ok(directory) => directory,
        Err(_) => return Some("restart deferred: evidence_unknown (attention required)".into()),
    };
    match hold_reason(&paths.home, &directory) {
        Ok(Some(Reason::StaleHold)) => {
            return Some("restart deferred: stale_hold (blocked)".into());
        }
        Ok(None | Some(Reason::ExplicitHold)) => {}
        Ok(Some(_)) => {}
        Err(_) => return Some("restart deferred: evidence_unknown (attention required)".into()),
    }
    let path = directory.join("restart-status.json");
    match private_read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) if value["deferred"] == true => Some(format!(
                "restart deferred: {} ({})",
                value["reason"].as_str().unwrap_or("evidence_unknown"),
                value["stage"].as_str().unwrap_or("blocked")
            )),
            Ok(_) => None,
            Err(_) => Some("restart deferred: evidence_unknown (attention required)".into()),
        },
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            None
        }
        Err(_) => Some("restart deferred: evidence_unknown (attention required)".into()),
    }
}

#[derive(Clone, Copy)]
struct Process {
    parent: u32,
    group: u32,
    zombie: bool,
}

/// No argv/environment is requested from the process table.
fn processes() -> Result<BTreeMap<u32, Process>> {
    let result = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,pgid=,stat="])
        .output()?;
    if !result.status.success() {
        bail!("process inventory unavailable");
    }
    let mut found = BTreeMap::new();
    for line in std::str::from_utf8(&result.stdout)?.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() != 4 {
            bail!("incomplete process inventory");
        }
        found.insert(
            fields[0].parse()?,
            Process {
                parent: fields[1].parse()?,
                group: fields[2].parse()?,
                zombie: fields[3].starts_with('Z'),
            },
        );
    }
    Ok(found)
}

fn live_task(leader: u32) -> Result<bool> {
    let all = processes()?;
    if !all.contains_key(&leader) {
        bail!("Claude missing from process inventory");
    }
    let mut owned = HashSet::from([leader]);
    loop {
        let before = owned.len();
        for (&pid, process) in &all {
            if process.group == leader || owned.contains(&process.parent) {
                owned.insert(pid);
            }
        }
        if owned.len() == before {
            break;
        }
    }
    let pids: Vec<_> = owned
        .into_iter()
        .filter(|pid| *pid != leader && all.get(pid).is_some_and(|p| !p.zombie))
        .collect();
    task_descriptors(&pids)
}

fn is_task_output(path: &Path) -> bool {
    // Unlinking a still-open task log does not end its process.
    let bytes = path.as_os_str().as_bytes();
    let path = Path::new(std::ffi::OsStr::from_bytes(
        bytes.strip_suffix(b" (deleted)").unwrap_or(bytes),
    ));
    let uid = unsafe { libc::geteuid() };
    let name = format!("claude-{uid}");
    let roots = [
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
    ];
    roots.iter().any(|root| {
        let root = root.canonicalize().unwrap_or_else(|_| root.clone());
        path.starts_with(root.join(&name))
            && path.extension().is_some_and(|ext| ext == "output")
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|dir| dir == "tasks")
    })
}

#[cfg(not(target_os = "macos"))]
fn task_descriptors(pids: &[u32]) -> Result<bool> {
    for pid in pids {
        for fd in [1, 2] {
            match std::fs::read_link(format!("/proc/{pid}/fd/{fd}")) {
                Ok(path) if is_task_output(&path) => return Ok(true),
                Ok(_) => {}
                // A descriptor may be closed, or its process may have exited.
                Err(error) if crate::exec::process_gone(&error) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(false)
}

#[cfg(target_os = "macos")]
fn task_descriptors(pids: &[u32]) -> Result<bool> {
    // Darwin <sys/proc_info.h>: libc supplies vnode_info_path but not these wrappers.
    // https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info.h
    #[repr(C)]
    struct FileInfo {
        flags: u32,
        status: u32,
        offset: libc::off_t,
        kind: i32,
        guards: u32,
    }
    #[repr(C)]
    struct VnodeFdInfo {
        file: FileInfo,
        path: libc::vnode_info_path,
    }
    const VNODE_PATH: i32 = 2;
    const VNODE: u32 = 1;
    for &pid in pids {
        let mut capacity = 64;
        let descriptors = loop {
            if capacity > 65_536 {
                bail!("descriptor inventory too large");
            }
            // SAFETY: proc_fdinfo contains only integer fields; the buffer is sized below.
            let mut fds: Vec<libc::proc_fdinfo> = (0..capacity)
                .map(|_| unsafe { std::mem::zeroed() })
                .collect();
            let size = std::mem::size_of_val(fds.as_slice());
            // SAFETY: errno is thread-local; proc_pidinfo writes at most `size` bytes.
            let bytes = unsafe {
                *libc::__error() = 0;
                libc::proc_pidinfo(
                    pid as i32,
                    libc::PROC_PIDLISTFDS,
                    0,
                    fds.as_mut_ptr().cast(),
                    size as i32,
                )
            };
            if bytes <= 0 {
                let error = std::io::Error::last_os_error();
                if bytes == 0 && error.raw_os_error() == Some(0) {
                    break Vec::new();
                }
                if crate::exec::process_gone(&error) {
                    break Vec::new();
                }
                return Err(error.into());
            }
            let bytes = bytes as usize;
            if bytes >= size {
                capacity *= 2;
                continue;
            }
            if bytes % std::mem::size_of::<libc::proc_fdinfo>() != 0 {
                bail!("partial descriptor inventory");
            }
            fds.truncate(bytes / std::mem::size_of::<libc::proc_fdinfo>());
            break fds;
        };
        for fd in descriptors
            .iter()
            .filter(|fd| matches!(fd.proc_fd, 1 | 2) && fd.proc_fdtype == VNODE)
        {
            // SAFETY: this C-layout buffer uses libc's exact vnode_info_path layout.
            let mut info: VnodeFdInfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<VnodeFdInfo>();
            // SAFETY: the kernel is given the buffer's actual byte length.
            let bytes = unsafe {
                libc::proc_pidfdinfo(
                    pid as i32,
                    fd.proc_fd,
                    VNODE_PATH,
                    (&mut info as *mut VnodeFdInfo).cast(),
                    size as i32,
                )
            };
            if bytes != size as i32 {
                let error = std::io::Error::last_os_error();
                if crate::exec::process_gone(&error) || error.raw_os_error() == Some(libc::EBADF) {
                    continue;
                }
                bail!("task descriptor path unavailable");
            }
            let bytes: Vec<u8> = info
                .path
                .vip_path
                .iter()
                .flatten()
                .map(|&b| b as u8)
                .collect();
            let end = bytes
                .iter()
                .position(|&b| b == 0)
                .context("truncated descriptor path")?;
            if is_task_output(Path::new(std::ffi::OsStr::from_bytes(&bytes[..end]))) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::super::renew::Idle;
    use super::*;
    use std::os::unix::process::CommandExt;

    struct Fixture {
        _home: tempfile::TempDir,
        child: std::process::Child,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn setup() -> (Fixture, Gate, super::super::renew::Idle) {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".claudectl/server/sessions/run-gate");
        private_dir(&dir).unwrap();
        let child = Command::new("/bin/sh")
            .args(["-c", "read -r _"])
            .stdin(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let gate = Gate::new(home.path(), &dir, child.id(), "work");
        let idle = super::super::renew::Idle {
            session: Some("same-session".into()),
            since: Some(0),
            ..Default::default()
        };
        (Fixture { _home: home, child }, gate, idle)
    }

    fn background_task(leader: u32) -> Fixture {
        let (_home, output) = task_output();
        let child = Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .stdout(output)
            .process_group(leader as i32)
            .spawn()
            .unwrap();
        Fixture { _home, child }
    }

    fn status_reason(gate: &Gate) -> Value {
        let bytes = private_read(&gate.directory.join("restart-status.json")).unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["reason"].clone()
    }

    fn deferred_run() -> (tempfile::TempDir, Paths, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().to_owned());
        let dir = root(&paths).join("sessions/run-ended");
        private_dir(&dir).unwrap();
        File::create(dir.join("owner.lock")).unwrap();
        let status = json!({"run":"run-ended","alias":"work","at":20,"session_id":"s",
            "deferred":true,"reason":"quiet_window","stage":"deferred","restart_deferred_total":7});
        atomic(&dir.join("restart-status.json"), &status).unwrap();
        (home, paths, dir)
    }

    #[test]
    fn a_completed_session_end_covers_an_orphaned_deferral() {
        let (_home, paths, dir) = deferred_run();
        let owner = File::open(dir.join("owner.lock")).unwrap();
        owner.lock().unwrap();
        super::super::renew::record_hook(
            dir.parent().unwrap(),
            &dir,
            r#"{"hook_event_name":"SessionEnd","session_id":"s"}"#,
            20,
        )
        .unwrap();
        assert_eq!(
            deferred_sessions(&paths).unwrap()[0]["reason"],
            "quiet_window"
        );
        drop(owner);
        let rows = deferred_sessions(&paths).unwrap();
        assert!(rows.is_empty(), "{rows:?}");
    }

    #[test]
    fn an_unbound_deferral_cannot_be_retired_by_a_later_stop() {
        let (_home, paths, dir) = deferred_run();
        let status = dir.join("restart-status.json");
        let receipt = dir.join("session-end-intent.done.1.20");
        for unbound in [
            json!({"deferred":true,"at":19}),
            json!({"deferred":true,"at":19,"session_id":null}),
            json!({"deferred":true,"at":19,"session_id":""}),
        ] {
            atomic(&status, &unbound).unwrap();
            for id in [json!("s"), Value::Null, json!("")] {
                atomic(&receipt, &json!({"at":20,"session_id":id})).unwrap();
                let rows = deferred_sessions(&paths).unwrap();
                assert_eq!(rows.len(), 1, "status {unbound}, receipt session {id}");
                assert_eq!(rows[0]["reason"], "stale_run");
                assert_eq!(rows[0]["stage"], "blocked");
                assert_eq!(rows[0]["attention_required"], true);
            }
        }
    }

    #[test]
    fn an_orphaned_deferral_stays_blocked_without_a_valid_covering_stop() {
        let (_home, paths, dir) = deferred_run();
        let assert_stale = || {
            let rows = deferred_sessions(&paths).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["reason"], "stale_run");
            assert_eq!(rows[0]["stage"], "blocked");
            assert_eq!(rows[0]["attention_required"], true);
        };
        assert_stale();
        let stop = json!({"at":21,"session_id":"s","owned_shutdown":false});
        atomic(&dir.join("session-end-intent.1"), &stop).unwrap();
        assert_stale();
        let done = dir.join("session-end-intent.done.1.21");
        for receipt in [
            json!({"at":19,"session_id":"s"}),
            json!({"at":21,"session_id":"other"}),
            json!({"at":21}),
            json!({"at":21,"session_id":""}),
            json!({"at":21,"session_id":null}),
            json!({"at":21,"session_id":"s","owned_shutdown":true}),
            json!({"at":21,"session_id":"s","owned_shutdown":"false"}),
            json!({"session_id":"s"}),
            json!([21, "s", false]),
        ] {
            atomic(&done, &receipt).unwrap();
            assert_stale();
        }
        atomic(&done, &stop).unwrap();
        let damaged = dir.join("session-end-intent.done.2.21");
        atomic(&damaged, &stop).unwrap();
        std::fs::write(&damaged, b"{").unwrap();
        assert_stale();
        std::fs::remove_file(&damaged).unwrap();
        std::fs::create_dir(&damaged).unwrap();
        assert_stale();
        std::fs::remove_dir(&damaged).unwrap();
        assert!(deferred_sessions(&paths).unwrap().is_empty());
    }

    #[test]
    fn a_completed_session_end_keeps_the_hold_and_its_deferral_count() {
        let (_home, paths, dir) = deferred_run();
        atomic(
            &dir.join("session-end-intent.done.1.21"),
            &json!({"at":21,"session_id":"s"}),
        )
        .unwrap();
        let pid = std::process::id();
        for (owner_started, reason, stage) in [
            ("previous incarnation".into(), "stale_hold", "blocked"),
            (process_start(pid).unwrap(), "explicit_hold", "deferred"),
        ] {
            let hold = json!({"run":"run-ended","alias":"work","reason":"maintenance",
                "owner_pid":pid,"owner_started":owner_started,"at":10});
            atomic(&hold_path(&paths.home, &dir).unwrap(), &hold).unwrap();
            let rows = deferred_sessions(&paths).unwrap();
            assert_eq!(rows.len(), 1);
            let row = &rows[0];
            assert_eq!(row["reason"], reason);
            assert_eq!(row["stage"], stage);
            assert_eq!(row["attention_required"] == true, reason == "stale_hold");
            assert_eq!(row["restart_deferred_total"], 7);
        }
    }

    #[test]
    fn auth_recovery_grants_a_live_background_task_thirty_seconds() {
        let Some((_leader, mut gate, mut idle)) = isolated_grace_fixture(&[]) else {
            return;
        };
        let _task = background_task(gate.pid);
        idle.auth_failed = idle.since;
        let start = Instant::now();
        for seconds in [0, 29, 30, 30, 31] {
            let at = start + Duration::from_secs(seconds);
            let clear = gate.check_at(&idle, Cause::AuthRecovery, i64::MAX, at);
            assert_eq!(clear, seconds >= 30, "at {seconds}s");
            if !clear {
                assert_eq!(status_reason(&gate), "background_task");
            }
            assert_eq!(gate.forced(Cause::AuthRecovery), None);
        }
    }

    #[test]
    fn background_task_grace_resets_on_new_failure_session_recovery_or_observed_task_gap() {
        let Some((_leader, mut gate, mut idle)) = isolated_grace_fixture(&[]) else {
            return;
        };
        let task = background_task(gate.pid);
        let start = Instant::now();
        let check = |gate: &mut Gate, idle: &_, seconds| {
            let at = start + Duration::from_secs(seconds);
            gate.check_at(idle, Cause::AuthRecovery, i64::MAX, at)
        };
        for (session, failure, seconds) in [("one", 1, 0), ("one", 2, 30), ("two", 2, 60)] {
            idle.session = Some(session.into());
            idle.auth_failed = Some(failure);
            assert!(!check(&mut gate, &idle, seconds));
            assert!(check(&mut gate, &idle, seconds + 30));
        }
        gate.recovered();
        assert!(!check(&mut gate, &idle, 90));
        assert!(check(&mut gate, &idle, 120));
        drop(task);
        assert!(check(&mut gate, &idle, 120));
        let _next_task = background_task(gate.pid);
        assert!(!check(&mut gate, &idle, 120));
    }

    #[test]
    fn renewal_and_failover_keep_their_background_task_veto() {
        let Some((_leader, mut gate, idle)) = isolated_grace_fixture(&[]) else {
            return;
        };
        let _task = background_task(gate.pid);
        let start = Instant::now();
        let expires = now();
        gate.request_at(Cause::Renewal, start, expires);
        for seconds in [0, 30, 599, 600] {
            let at = start + Duration::from_secs(seconds);
            assert!(!gate.check_at(&idle, Cause::Failover, expires, at));
            assert_eq!(status_reason(&gate), "background_task");
            let renewal = gate.check_at(&idle, Cause::Renewal, expires, at);
            assert_eq!(renewal, seconds == 600);
            if seconds < 600 {
                assert_eq!(status_reason(&gate), "background_task");
            }
        }
    }

    // Run the case in a clean child; only that child creates the fixture.
    fn isolated_grace_fixture(settings: &[(&str, &str)]) -> Option<(Fixture, Gate, Idle)> {
        let thread = std::thread::current();
        let name = thread.name().unwrap();
        const CHILD: &str = "CLAUDECTL_TEST_GRACE_CHILD";
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return Some(setup());
        }
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env_clear()
            .env(CHILD, name)
            .envs(settings.iter().copied())
            .status()
            .unwrap();
        assert!(status.success());
        None
    }

    #[test]
    fn background_task_grace_is_clamped_to_the_configured_max_wait() {
        if let Some((_leader, gate, _)) = isolated_grace_fixture(&[
            ("CLAUDECTL_RESTART_MAX_WAIT_SECS", "7"),
            ("CLAUDECTL_AUTH_RECOVERY_BGTASK_GRACE_SECS", "90"),
        ]) {
            assert_eq!(gate.auth_bgtask_grace, Duration::from_secs(7));
        }
    }

    #[test]
    fn background_task_grace_preserves_other_auth_recovery_vetoes() {
        let settings = [("HERDR_TAB_ID", "grace-test")];
        let Some((_leader, mut gate, mut idle)) = isolated_grace_fixture(&settings) else {
            return;
        };
        let _task = background_task(gate.pid);
        idle.auth_failed = idle.since;
        let cause = Cause::AuthRecovery;
        let start = Instant::now();
        assert!(!gate.check_at(&idle, cause, i64::MAX, start));
        let at = start + Duration::from_secs(30);
        assert!(gate.check_at(&idle, cause, i64::MAX, at));
        let intent = gate.directory.join("session-end-intent.1");
        let end = json!({"at":now(),"session_id":idle.session});
        let hold_file = hold_path(&gate.home, &gate.directory).unwrap();
        let pending = gate.directory.join(format!("hook-pending.{}", gate.pid));
        let hook_error = gate.directory.join("hook-error");
        let hold = json!({"run":"run-gate","reason":"step","at":0,"alias":"work",
            "owner_pid":gate.pid,"owner_started":process_start(gate.pid).unwrap()});
        for (path, contents, reason) in [
            (hold_file, hold, Some("explicit_hold")),
            (intent.clone(), end, None),
            (intent, json!({}), Some("exit_intent_unknown")),
            (pending, json!({"pid":gate.pid}), Some("queued_hook")),
            (hook_error, Value::Null, Some("evidence_unknown")),
        ] {
            atomic(&path, &contents).unwrap();
            assert!(!gate.check_at(&idle, cause, i64::MAX, at));
            if let Some(reason) = reason {
                assert_eq!(status_reason(&gate), reason);
            }
            std::fs::remove_file(path).unwrap();
        }
        assert!(gate.check_at(&idle, cause, i64::MAX, at));
        idle.since = None;
        assert!(!gate.check_at(&idle, cause, i64::MAX, at));
        assert_eq!(status_reason(&gate), "running_turn");
        idle.since = idle.auth_failed;
        let dir = gate.home.join("Code/.fleet/voice-between");
        private_dir(&dir).unwrap();
        let outbox = dir.join("slack-outbox.md");
        std::fs::write(outbox, "grace-test [starting] FLT-1 step\n").unwrap();
        assert!(!gate.check_at(&idle, cause, i64::MAX, at));
        assert_eq!(status_reason(&gate), "open_production_step");
    }

    #[test]
    fn a_weekly_limit_message_cannot_replace_current_account_evidence() {
        use super::super::{Usage, failover, renew};

        let failed_at = 1_800_000_000_000;
        let sampled_at = failed_at + 1_000;
        let poll_at = sampled_at + 300_000;
        let iso_time = |at| {
            chrono::DateTime::from_timestamp_millis(at)
                .unwrap()
                .to_rfc3339()
        };
        let fresh_cache = json!({
            "data": {
                "five_hour": {"utilization": 0.0},
                "seven_day": {"utilization": 100.0, "resets_at": iso_time(sampled_at + 3_600_000)},
                "extra_usage": {"is_enabled": false}
            },
            "observed_at": failed_at - 1_000,
            "next_retry_at": poll_at,
            "stale": false,
            "error": null
        });
        let validate = |usage| {
            let usage: Usage = serde_json::from_value(usage).unwrap();
            failover::confirm_with_clock(&usage, failed_at, || sampled_at)
        };
        assert_eq!(
            validate(fresh_cache.clone()),
            failover::Confirm::Limit {
                weekly_until: Some(poll_at)
            },
            "a full, current weekly cache is an eligible positive control"
        );

        for (case, pointer, value) in [
            ("stale", "/stale", json!(true)),
            ("provider error", "/error", json!("usage_unavailable")),
            (
                "reset reached",
                "/data/seven_day/resets_at",
                json!(iso_time(sampled_at)),
            ),
            ("missing reset", "/data/seven_day/resets_at", Value::Null),
            ("cache expired", "/next_retry_at", json!(sampled_at)),
            ("room left", "/data/seven_day/utilization", json!(10.0)),
        ] {
            let mut usage = fresh_cache.clone();
            *usage.pointer_mut(pointer).unwrap() = value;
            let confirmation = validate(usage);
            assert_eq!(confirmation, failover::Confirm::NotYet, "{case}");

            let (_fixture, mut gate, _) = setup();
            let directory = &gate.directory;
            for (at, event) in [
                (
                    failed_at - 2,
                    json!({"hook_event_name":"SessionStart","session_id":"s"}),
                ),
                (
                    failed_at - 1,
                    json!({"hook_event_name":"UserPromptSubmit","session_id":"s"}),
                ),
                (
                    failed_at,
                    json!({"hook_event_name":"StopFailure","session_id":"s",
                    "error":"rate_limit","error_details":"You've hit your weekly limit · resets 9pm"}),
                ),
            ] {
                renew::record_hook(
                    directory.parent().unwrap(),
                    directory,
                    &event.to_string(),
                    at,
                )
                .unwrap();
            }
            let events = std::fs::read_to_string(directory.join("events")).unwrap();
            let mut idle = renew::Idle::default();
            renew::fold(&mut idle, &renew::parse_events(&events));
            assert_eq!(idle.limited, Some(("s".into(), failed_at)));
            let pending = directory.join(format!("hook-pending.{}", std::process::id()));
            let status_path = directory.join("restart-status.json");
            gate.confirm_weekly_limit(&idle, &confirmation);

            let assert_blocked = |gate: &mut Gate, at, reason: &str| {
                assert!(
                    !gate.check_at(&idle, Cause::Failover, i64::MAX, at),
                    "{case}"
                );
                let status: Value =
                    serde_json::from_slice(&private_read(&status_path).unwrap()).unwrap();
                assert_eq!(status["reason"], reason, "{case}");
                assert_eq!(status["cause"], "failover", "{case}");
            };
            let start = Instant::now();
            assert_blocked(&mut gate, start, "quiet_window");

            // Sample the queued intent and the new quiet window after it clears.
            atomic(&pending, &json!({"pid": std::process::id()})).unwrap();
            let next = start + QUIET_WINDOW;
            assert_blocked(&mut gate, next, "queued_hook");
            std::fs::remove_file(&pending).unwrap();
            assert_blocked(&mut gate, next, "quiet_window");

            // Malformed hook evidence also blocks and resets observed quiet.
            atomic(&pending, &json!({"pid": 0})).unwrap();
            let invalid_at = next + QUIET_WINDOW;
            assert_blocked(&mut gate, invalid_at, "evidence_unknown");
            std::fs::remove_file(pending).unwrap();
            assert_blocked(&mut gate, invalid_at, "quiet_window");
            let quiet_at = invalid_at + QUIET_WINDOW;
            assert_blocked(
                &mut gate,
                quiet_at - Duration::from_millis(1),
                "quiet_window",
            );
            assert!(
                gate.check_at(&idle, Cause::Failover, i64::MAX, quiet_at),
                "{case}"
            );
        }
    }

    #[test]
    fn auth_recovery_requires_this_sessions_auth_failure() {
        let (_home, mut gate, idle) = setup();
        assert!(!gate.check_at(&idle, Cause::AuthRecovery, now() - 1, Instant::now()));
        let status: Value = serde_json::from_slice(
            &private_read(&gate.directory.join("restart-status.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(status["reason"], "auth_not_failed");
        assert_eq!(status["restart_deferred_total"], 0);
        let journal =
            std::fs::read_to_string(gate.home.join(".claudectl/server/restart-decisions.jsonl"))
                .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(journal.trim()).unwrap()["event"],
            "restart_skipped"
        );
    }

    #[test]
    fn auth_recovery_waits_for_a_running_turn_until_its_deadline() {
        let (_home, mut gate, mut idle) = setup();
        idle.auth_failed = Some(now());
        idle.since = None;
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::AuthRecovery, i64::MAX, start));
        let status: Value = serde_json::from_slice(
            &private_read(&gate.directory.join("restart-status.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(status["reason"], "running_turn");
        assert!(!gate.check_at(
            &idle,
            Cause::AuthRecovery,
            i64::MAX,
            start + Duration::from_secs(599)
        ));
        assert!(gate.check_at(
            &idle,
            Cause::AuthRecovery,
            i64::MAX,
            start + Duration::from_secs(600)
        ));
    }

    #[test]
    fn blocked_auth_recovery_admits_recent_input_with_or_without_a_cron_fire() {
        for cron_fired in [false, true] {
            let (_home, mut gate, mut idle) = setup();
            let terminal = gate.directory.join("terminal");
            File::create(&terminal).unwrap();
            gate = gate.with_terminal(Some(terminal));
            if cron_fired {
                let transcript = gate.directory.join("transcript.jsonl");
                atomic(
                    &gate.directory.join("model-transcript.json"),
                    &json!({"path":transcript,"session_id":idle.session}),
                )
                .unwrap();
                let fire = json!({"type":"user","sessionId":idle.session,
                    "wakeupSource":"schedule_wakeup","timestamp":chrono::Utc::now().to_rfc3339()});
                std::fs::write(transcript, format!("{fire}\n")).unwrap();
            }
            idle.since = Some(now());
            idle.auth_failed = idle.since;
            assert!(
                gate.admit(&idle, Cause::AuthRecovery, i64::MAX).is_ok(),
                "confirmed authentication failure, cron_fired={cron_fired}"
            );
            assert_eq!(gate.forced(Cause::AuthRecovery), None);
        }
    }

    fn record_cron_fire(gate: &Gate, idle: &Idle) {
        let transcript = gate.directory.join("transcript.jsonl");
        atomic(
            &gate.directory.join("model-transcript.json"),
            &json!({"path":transcript,"session_id":idle.session}),
        )
        .unwrap();
        let fire = json!({"type":"user","sessionId":idle.session,
            "wakeupSource":"schedule_wakeup","timestamp":chrono::Utc::now().to_rfc3339()});
        std::fs::write(transcript, format!("{fire}\n")).unwrap();
    }

    #[test]
    fn blocked_usage_reads_during_cooldown_keep_one_deferral() {
        let (_fixture, mut gate, mut idle) = setup();
        let failed_at = now();
        idle.since = Some(failed_at);
        idle.limited = Some((idle.session.clone().unwrap(), failed_at));
        let terminal = gate.directory.join("terminal");
        File::create(&terminal).unwrap();
        gate = gate.with_terminal(Some(terminal));
        gate.cron_cooldown = Duration::from_secs(120);
        record_cron_fire(&gate, &idle);
        let journal = gate.home.join(".claudectl/server/restart-decisions.jsonl");
        assert!(!gate.check(&idle, Cause::Failover, i64::MAX));
        assert_eq!(status_reason(&gate), "cron_cooldown");
        let first = std::fs::read(&journal).unwrap();
        let count = gate.total;
        for _ in 0..2 {
            assert!(!gate.check(&idle, Cause::Failover, i64::MAX));
            assert!(!gate.can_confirm_limit(&idle, failed_at, i64::MAX));
        }
        assert_eq!(gate.total, count);
        assert_eq!(std::fs::read(journal).unwrap(), first);
        // A delayed monitor tick after cooldown must start the ordinary quiet
        // wait at that tick, even though it saw the same terminal input earlier.
        gate.cron_cooldown = Duration::ZERO;
        let after_cooldown = Instant::now() + QUIET_WINDOW;
        assert!(!gate.check_at(&idle, Cause::Failover, i64::MAX, after_cooldown));
        assert_eq!(gate.quiet.as_ref().unwrap().since, after_cooldown);
    }

    #[test]
    fn confirmed_fable_limit_skips_cron_and_quiet_waits_for_the_failed_turn() {
        use super::super::{Usage, failover};

        let (_fixture, mut gate, mut idle) = setup();
        let sample = chrono::Utc::now();
        let failed_at = sample.timestamp_millis();
        idle.since = Some(failed_at);
        idle.limited = Some((idle.session.clone().unwrap(), failed_at));
        let cause = Cause::Failover;
        assert!(!gate.check(&idle, cause, i64::MAX));
        assert_eq!(status_reason(&gate), "quiet_window");
        gate.cron_cooldown = Duration::from_secs(120);
        record_cron_fire(&gate, &idle);
        assert!(!gate.check(&idle, cause, i64::MAX));
        assert_eq!(status_reason(&gate), "cron_cooldown");
        assert!(gate.can_confirm_limit(&idle, failed_at, i64::MAX));
        assert!(!gate.check(&idle, cause, i64::MAX));

        let usage: Usage =
            serde_json::from_value(crate::fable_usage::before_failure(sample)).unwrap();
        let confirmation = failover::confirm_with_clock(&usage, failed_at, now);
        gate.confirm_weekly_limit(&idle, &confirmation);
        assert!(gate.check(&idle, cause, i64::MAX));

        let hold = hold_path(&gate.home, &gate.directory).unwrap();
        atomic(
            &hold,
            &json!({"run":"run-gate","alias":"work","reason":"step","at":failed_at,
            "owner_pid":gate.pid,"owner_started":process_start(gate.pid).unwrap()}),
        )
        .unwrap();
        assert!(!gate.check(&idle, cause, i64::MAX));
        assert_eq!(status_reason(&gate), "explicit_hold");
        std::fs::remove_file(hold).unwrap();
        let intent = gate.directory.join("session-end-intent.1");
        atomic(&intent, &json!({"at":failed_at,"session_id":idle.session})).unwrap();
        assert!(!gate.check(&idle, cause, i64::MAX));
        std::fs::remove_file(intent).unwrap();
        assert!(gate.check(&idle, cause, i64::MAX));
        let terminal = gate.directory.join("terminal");
        File::create(&terminal).unwrap();
        gate = gate.with_terminal(Some(terminal));
        assert!(!gate.check(&idle, cause, i64::MAX));
        assert_eq!(status_reason(&gate), "quiet_window");
        gate = gate.with_terminal(None);
        idle.since = None;
        assert!(!gate.can_confirm_limit(&idle, failed_at, i64::MAX));
        gate.cron_cooldown = Duration::ZERO;
        assert!(!gate.check(&idle, cause, i64::MAX));
        assert_eq!(status_reason(&gate), "running_turn");
    }

    #[test]
    fn a_confirmed_login_loss_skips_quiet_and_cron_waits_but_not_workload_vetoes() {
        let (_home, mut gate, mut idle) = setup();
        record_cron_fire(&gate, &idle);
        idle.since = Some(now());
        idle.auth_failed = idle.since;
        assert!(!gate.check(&idle, Cause::Failover, i64::MAX));
        // The check before the server reads neither confirms the loss nor counts a deferral.
        let deferred = gate.total;
        assert!(gate.can_confirm_login_loss(&idle, i64::MAX));
        assert_eq!(gate.total, deferred);
        assert!(!gate.check(&idle, Cause::Failover, i64::MAX));
        gate.confirm_login_loss(true);
        assert!(gate.check(&idle, Cause::Failover, i64::MAX));
        assert!(!gate.check(&idle, Cause::Renewal, i64::MAX));
        // Expiry alone also makes the token dead; a live token keeps the waits.
        idle.auth_failed = None;
        assert!(gate.check(&idle, Cause::Failover, now() - 1));
        assert!(!gate.check(&idle, Cause::Failover, i64::MAX));
        idle.auth_failed = idle.since;
        let marker = gate.directory.join("session-end-intent.1");
        atomic(&marker, &json!({"at":now(),"session_id":idle.session})).unwrap();
        assert!(!gate.check(&idle, Cause::Failover, i64::MAX));
        std::fs::remove_file(marker).unwrap();
        idle.since = None;
        assert!(!gate.check(&idle, Cause::Failover, i64::MAX));
    }

    #[test]
    fn blocked_auth_recovery_requires_clear_session_end_intent() {
        let (_home, mut gate, mut idle) = setup();
        idle.auth_failed = Some(now());
        let marker = gate.directory.join("session-end-intent.1");
        atomic(&marker, &json!({"at":now(),"session_id":idle.session})).unwrap();
        assert!(gate.admit(&idle, Cause::AuthRecovery, i64::MAX).is_err());
        std::fs::write(&marker, b"{").unwrap();
        assert!(gate.admit(&idle, Cause::AuthRecovery, i64::MAX).is_err());
        std::fs::remove_file(marker).unwrap();
        assert!(gate.admit(&idle, Cause::AuthRecovery, i64::MAX).is_ok());
    }

    #[test]
    fn cron_cooldown_vetoes_renewal_and_failover_even_after_the_deadline() {
        for cause in [Cause::Renewal, Cause::Failover] {
            let (_home, mut gate, idle) = setup();
            let transcript = gate.directory.join("transcript.jsonl");
            atomic(
                &gate.directory.join("model-transcript.json"),
                &json!({"path":transcript,"session_id":idle.session}),
            )
            .unwrap();
            let start = Instant::now();
            gate.request_at(cause, start, now());
            assert!(!gate.check_at(&idle, cause, now(), start));
            let fire = json!({"type":"user","sessionId":idle.session,
                "wakeupSource":"schedule_wakeup", "timestamp":chrono::Utc::now().to_rfc3339()});
            std::fs::write(&transcript, format!("{fire}\n")).unwrap();
            assert!(!gate.check_at(&idle, cause, now(), start + Duration::from_secs(600)));
            let status: Value = serde_json::from_slice(
                &private_read(&gate.directory.join("restart-status.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(status["reason"], "cron_cooldown");
            assert!(status["activity"]["last_cron_fire_at"].is_i64());
            let records = std::fs::read_to_string(
                gate.home.join(".claudectl/server/restart-decisions.jsonl"),
            )
            .unwrap();
            assert!(records.lines().any(
                |line| serde_json::from_str::<Value>(line).unwrap()["reason"] == "cron_cooldown"
            ));
            // A zero cooldown is an explicit configuration choice.
            gate.cron_cooldown = Duration::ZERO;
            if cause == Cause::Failover {
                assert!(!gate.check_at(&idle, cause, now(), start + Duration::from_secs(600)));
            }
            assert!(gate.check_at(&idle, cause, now(), start + Duration::from_secs(1200)));
        }
    }

    #[test]
    fn auth_failure_cannot_extend_an_existing_renewal_deadline() {
        let (_home, mut gate, mut idle) = setup();
        let start = Instant::now();
        idle.since = None;
        gate.request_at(Cause::Renewal, start, now() + 240_000);
        assert!(!gate.check_at(&idle, Cause::Renewal, now(), start));
        idle.auth_failed = Some(now());
        assert!(!gate.check_at(
            &idle,
            Cause::AuthRecovery,
            now(),
            start + Duration::from_secs(300)
        ));
        assert!(!gate.check_at(
            &idle,
            Cause::AuthRecovery,
            now(),
            start + Duration::from_secs(599)
        ));
        assert!(gate.check_at(
            &idle,
            Cause::AuthRecovery,
            now(),
            start + Duration::from_secs(600)
        ));
    }

    #[test]
    fn cron_cooldown_expires_at_the_configured_boundary() {
        for age in [119, 121] {
            let (_home, mut gate, idle) = setup();
            gate.max_wait = Duration::ZERO;
            gate.request_at(Cause::Renewal, Instant::now(), now());
            let transcript = gate.directory.join("transcript.jsonl");
            atomic(
                &gate.directory.join("model-transcript.json"),
                &json!({"path":transcript,"session_id":idle.session}),
            )
            .unwrap();
            let fire = json!({"type":"user","sessionId":idle.session,
                "wakeupSource":"loop_wakeup", "timestamp":(chrono::Utc::now() - chrono::Duration::seconds(age)).to_rfc3339()});
            std::fs::write(&transcript, format!("{fire}\n")).unwrap();
            assert_eq!(gate.check(&idle, Cause::Renewal, now()), age == 121);
        }
    }

    #[test]
    fn a_session_change_starts_its_own_auth_wait() {
        let (_home, mut gate, mut idle) = setup();
        idle.since = None;
        idle.auth_failed = Some(now());
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::AuthRecovery, now(), start));
        idle.session = Some("another-session".into());
        assert!(!gate.check_at(
            &idle,
            Cause::AuthRecovery,
            now(),
            start + Duration::from_secs(600)
        ));
        assert!(gate.check_at(
            &idle,
            Cause::AuthRecovery,
            now(),
            start + Duration::from_secs(1200)
        ));
    }

    #[test]
    fn idle_renewal_preserves_observed_quiet_after_a_redundant_idle_prompt() {
        use super::super::renew::{Event, fold};
        const EXPIRES: i64 = 1_797_989_940_389;
        const FIRST_IDLE_SAMPLE: i64 = 1_797_989_129_835;
        let (_home, mut gate, mut idle) = setup();
        let start = Instant::now();
        let sample = |at: i64| start + Duration::from_millis((at - FIRST_IDLE_SAMPLE) as u64);
        let expires = |at: i64| now() + (EXPIRES - at);
        let terminal = gate.directory.join("terminal");
        let file = File::create(&terminal).unwrap();
        file.set_times(std::fs::FileTimes::new().set_accessed(std::time::UNIX_EPOCH))
            .unwrap();
        gate = gate.with_terminal(Some(terminal));
        gate.max_wait = Duration::from_secs(600);
        let cause = Cause::Renewal;
        gate.revisions("held", None, Some("held"), EXPIRES, None);
        fold(&mut idle, &[(1_797_988_414_422, Event::Prompt)]);
        assert!(!gate.check_at(&idle, cause, expires(FIRST_IDLE_SAMPLE), start));
        fold(&mut idle, &[(1_797_989_127_354, Event::Stop)]);
        assert!(!gate.check_at(&idle, cause, expires(FIRST_IDLE_SAMPLE), start));
        let notification = 1_797_989_190_083;
        fold(&mut idle, &[(notification, Event::IdlePrompt)]);
        assert!(!gate.check_at(&idle, cause, expires(notification), sample(notification)));

        let warn = 1_797_989_641_971;
        gate.request_at(cause, sample(warn), expires(warn));
        assert!(!gate.check_at(&idle, cause, expires(warn), sample(warn)));
        let warning = journal_rows(&gate).pop().unwrap();
        assert_eq!(warning["stage"], "warn");
        assert_eq!(warning["reason"], "quiet_window");
        assert_eq!(warning["current_revision"], "held");
        let open = FIRST_IDLE_SAMPLE + 600_000;
        assert!(!gate.check_at(&idle, cause, expires(open - 1), sample(open - 1)));
        let eligible = gate.check_at(&idle, cause, expires(open), sample(open));
        let pending = 1_797_989_792_559;
        assert!(gate.check_at(&idle, cause, expires(pending), sample(pending)));
        assert_eq!(status_reason(&gate), "restart_pending");
        assert_eq!(gate.forced(cause), None);

        let input = 1_797_989_807_634;
        file.set_times(std::fs::FileTimes::new().set_accessed(std::time::SystemTime::now()))
            .unwrap();
        assert!(!gate.check_at(&idle, cause, expires(input), sample(input)));
        fold(&mut idle, &[(1_797_989_908_019, Event::Prompt)]);
        assert!(!gate.check_at(&idle, cause, -1, sample(1_797_989_943_049)));
        assert_eq!(status_reason(&gate), "running_turn");
        fold(&mut idle, &[(1_797_990_167_382, Event::AuthFailed)]);
        assert!(gate.check_at(&idle, Cause::AuthRecovery, -1, sample(1_797_990_168_468)));
        assert!(eligible, "idle notification cost a minute of admission");
    }

    fn resumed_gate() -> (Fixture, Gate, Idle) {
        let (home, mut prior, idle) = setup();
        assert!(!prior.check(&idle, Cause::Renewal, now() + 120_000));
        let gate = Gate::new(&prior.home, &prior.directory, prior.pid, "work");
        (home, gate, idle)
    }

    #[test]
    fn startup_keeps_timeout_expiry_and_hook_errors_visible() {
        let (_home, mut gate, _) = resumed_gate();
        for (waiting, expiry) in [(false, i64::MAX), (true, now() + 120_000), (true, now())] {
            gate.awaiting_session = waiting;
            assert!(!gate.check(&Idle::default(), Cause::Renewal, expiry));
            assert_eq!(status_reason(&gate), "evidence_unknown");
        }
        File::create(gate.directory.join("hook-error")).unwrap();
        assert!(!gate.check(&Idle::default(), Cause::Renewal, i64::MAX));
        assert_eq!(status_reason(&gate), "evidence_unknown");
    }

    #[test]
    fn resumed_turns_do_not_count_as_renewals_until_the_margin() {
        use super::super::renew::{Event, fold};
        let (_home, mut gate, mut idle) = resumed_gate();
        let cause = Cause::Renewal;
        let start = Instant::now();
        let expiry = now() + 28_800_000;
        record_cron_fire(&gate, &idle);
        gate.cron_cooldown = Duration::from_secs(120);
        assert!(!gate.check_at(&idle, cause, expiry, start));
        assert!(gate.quiet.is_none());
        gate.cron_cooldown = Duration::ZERO;
        assert!(!gate.check_at(&idle, cause, expiry, start));
        assert!(gate.quiet.is_some());
        let pid = std::process::id();
        let marker = gate.directory.join(format!("hook-pending.{pid}"));
        atomic(&marker, &json!({"pid":pid})).unwrap();
        assert!(!gate.check_at(&idle, cause, expiry, start));
        assert!(gate.quiet.is_none());
        std::fs::remove_file(marker).unwrap();
        let turns = [Event::Prompt, Event::Stop, Event::Prompt, Event::Stop];
        for (i, event) in turns.into_iter().enumerate() {
            fold(&mut idle, &[(i as i64, event)]);
            assert!(!gate.check_at(&idle, cause, expiry, start + Duration::from_secs(i as u64)));
        }
        assert_eq!(written_status(&gate)["deferred"], false);
        assert_eq!(written_status(&gate)["restart_deferred_total"], 1);
        let warning = now() + 240_000;
        assert!(!gate.check_at(&idle, cause, warning, start + QUIET_WINDOW));
        assert_eq!(status_reason(&gate), "quiet_window");
        assert_eq!(written_status(&gate)["stage"], "warn");
        let open = start + QUIET_WINDOW + Duration::from_secs(3);
        assert!(gate.check_at(&idle, cause, warning, open));
    }

    #[test]
    fn resumed_hold_survives_cron_cooldown_without_recounting() {
        let (_home, mut gate, idle) = resumed_gate();
        let cause = Cause::Renewal;
        let path = hold_path(&gate.home, &gate.directory).unwrap();
        let hold = json!({"run":"run-gate","reason":"step","at":0,"alias":"work",
            "owner_pid":gate.pid,"owner_started":process_start(gate.pid).unwrap()});
        atomic(&path, &hold).unwrap();
        record_cron_fire(&gate, &idle);
        let held = "explicit_hold";
        for (secs, reason) in [(0, held), (120, "cron_cooldown"), (0, held)] {
            gate.cron_cooldown = Duration::from_secs(secs);
            assert!(!gate.check(&idle, cause, i64::MAX));
            assert_eq!(status_reason(&gate), reason);
            assert_eq!(gate.total, 2);
        }
        gate.awaiting_session = true;
        assert!(!gate.check(&Idle::default(), cause, i64::MAX));
        assert_eq!(status_reason(&gate), held);
    }

    #[test]
    fn option_b_requires_ten_continuous_minutes_of_observed_quiet() {
        for cause in [Cause::Renewal, Cause::Failover] {
            let (_home, mut gate, idle) = setup();
            let start = std::time::Instant::now();
            assert!(!gate.check_at(&idle, cause, i64::MAX, start));
            assert!(!gate.check_at(&idle, cause, i64::MAX, start + Duration::from_secs(599)));
            assert!(
                gate.check_at(&idle, cause, i64::MAX, start + Duration::from_secs(600)),
                "B may admit only after a full ten-minute observation window"
            );
        }
    }

    #[test]
    fn renewal_deadline_survives_changing_workload_and_repeated_requests() {
        let (_home, mut gate, mut idle) = setup();
        let start = Instant::now();
        idle.since = None;
        gate.request_at(Cause::Renewal, start, now() + 240_000);
        assert!(!gate.check_at(&idle, Cause::Renewal, i64::MAX, start));
        gate.request_at(
            Cause::Renewal,
            start + Duration::from_secs(599),
            now() + 240_000,
        );
        assert!(!gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(599)
        ));
        File::create(gate.directory.join("hook-error")).unwrap();
        assert!(gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(600)
        ));
        assert!(!gate.check_at(
            &idle,
            Cause::Failover,
            i64::MAX,
            start + Duration::from_secs(601)
        ));
    }

    #[test]
    fn option_b_observed_activity_restarts_the_entire_window() {
        let (_home, mut gate, mut idle) = setup();
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::Renewal, i64::MAX, start));
        idle.since = Some(1);
        assert!(!gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(599)
        ));
        assert!(
            !gate.check_at(
                &idle,
                Cause::Renewal,
                i64::MAX,
                start + Duration::from_secs(600)
            ),
            "a new completed turn must not inherit old quiet time"
        );
        assert!(gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(1199)
        ));
    }

    #[test]
    fn option_b_blockers_restart_quiet_and_expiry_never_shortens_it() {
        for cause in [Cause::Renewal, Cause::Failover] {
            for blocker in ["turn", "hold", "pending", "damaged"] {
                let (_home, mut gate, mut idle) = setup();
                let start = Instant::now();
                assert!(!gate.check_at(&idle, cause, now() - 1, start));
                let path = if blocker == "pending" {
                    gate.directory
                        .join(format!("hook-pending.{}", std::process::id()))
                } else {
                    hold_path(&gate.home, &gate.directory).unwrap()
                };
                match blocker {
                    "turn" => idle.since = None,
                    "hold" => atomic(
                        &path,
                        &Hold {
                            run: "run-gate".into(),
                            reason: "production".into(),
                            owner_pid: std::process::id(),
                            owner_started: process_start(std::process::id()).unwrap(),
                            at: now(),
                            alias: "work".into(),
                        },
                    )
                    .unwrap(),
                    "pending" => atomic(&path, &json!({"pid": std::process::id()})).unwrap(),
                    _ => {
                        private_dir(path.parent().unwrap()).unwrap();
                        std::fs::write(&path, "broken").unwrap();
                    }
                }
                assert!(!gate.check_at(&idle, cause, now() - 1, start + Duration::from_secs(599)));
                if blocker == "turn" {
                    idle.since = Some(0);
                } else {
                    std::fs::remove_file(&path).unwrap();
                }
                assert!(!gate.check_at(&idle, cause, now() - 1, start + Duration::from_secs(600)));
                assert!(!gate.check_at(&idle, cause, now() - 1, start + Duration::from_secs(1199)));
                assert!(
                    gate.check_at(&idle, cause, now() - 1, start + Duration::from_secs(1200)),
                    "{blocker}"
                );
            }
        }
    }

    #[test]
    fn option_b_each_hook_record_resets_quiet_even_with_the_same_idle_timestamp() {
        let (_home, mut gate, mut idle) = setup();
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::Renewal, i64::MAX, start));
        super::super::renew::fold(&mut idle, &[(0, super::super::renew::Event::IdlePrompt)]);
        assert!(!gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(599)
        ));
        assert!(!gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(600)
        ));
        assert!(gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(1199)
        ));
        idle.session = Some("next-session".into());
        assert!(!gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(1200)
        ));
    }

    #[test]
    fn option_b_terminal_activity_resets_quiet_and_unreadable_terminal_blocks() {
        let (_home, mut gate, idle) = setup();
        let terminal = gate.directory.join("synthetic-terminal");
        let file = File::create(&terminal).unwrap();
        file.set_times(
            std::fs::FileTimes::new().set_accessed(std::time::UNIX_EPOCH + Duration::from_secs(1)),
        )
        .unwrap();
        gate = gate.with_terminal(Some(terminal.clone()));
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::Renewal, i64::MAX, start));
        assert!(gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(600)
        ));
        file.set_times(std::fs::FileTimes::new().set_accessed(std::time::SystemTime::now()))
            .unwrap();
        assert!(!gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(601)
        ));
        assert!(!gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(1201)
        ));
        std::fs::remove_file(terminal).unwrap();
        assert!(!gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(1801)
        ));
        let status: Value = serde_json::from_slice(
            &private_read(&gate.directory.join("restart-status.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(status["reason"], "evidence_unknown");
    }

    #[test]
    fn auth_recovery_waits_for_terminal_observation_until_the_deadline() {
        let (_home, mut gate, mut idle) = setup();
        idle.auth_failed = Some(now());
        let terminal = gate.directory.join("synthetic-terminal");
        File::create(&terminal).unwrap();
        gate = gate.with_terminal(Some(terminal.clone()));
        let start = Instant::now();
        assert!(gate.check_at(&idle, Cause::AuthRecovery, now() - 1, start));
        std::fs::remove_file(terminal).unwrap();
        assert!(!gate.check_at(
            &idle,
            Cause::AuthRecovery,
            now() - 1,
            start + Duration::from_secs(599)
        ));
        assert!(gate.check_at(
            &idle,
            Cause::AuthRecovery,
            now() - 1,
            start + Duration::from_secs(600)
        ));
    }

    #[test]
    fn restart_policy_named_state_transitions_preserve_the_deadline() {
        let start = Instant::now();
        let waiting = RestartState::Watching.transition(RestartEvent::RenewalRequested(start));
        assert_eq!(
            waiting,
            RestartState::Waiting {
                requested_at: start
            }
        );
        assert_eq!(
            waiting.transition(RestartEvent::RenewalRequested(
                start + Duration::from_secs(599)
            )),
            waiting
        );
        assert_eq!(
            waiting.transition(RestartEvent::Tick(
                start + Duration::from_secs(599),
                QUIET_WINDOW
            )),
            waiting
        );
        let ready = waiting.transition(RestartEvent::Tick(
            start + Duration::from_secs(600),
            QUIET_WINDOW,
        ));
        assert_eq!(
            ready,
            RestartState::Ready {
                reason: Forced::RenewalDeadline,
                requested_at: Some(start)
            }
        );
        assert_eq!(
            ready.transition(RestartEvent::AuthFailed),
            RestartState::Ready {
                reason: Forced::AuthRecovery,
                requested_at: Some(start)
            }
        );
        assert_eq!(
            ready.transition(RestartEvent::Signalled),
            RestartState::Restarting
        );
        assert_eq!(
            RestartState::Restarting.transition(RestartEvent::AuthFailed),
            RestartState::Restarting
        );
        assert_eq!(
            RestartState::Ready {
                reason: Forced::AuthRecovery,
                requested_at: None
            }
            .transition(RestartEvent::Recovered),
            RestartState::Watching
        );
    }

    #[test]
    fn transient_auth_does_not_reset_a_pending_renewal_deadline() {
        let start = Instant::now();
        let waiting = RestartState::Watching.transition(RestartEvent::RenewalRequested(start));
        let recovered = waiting
            .transition(RestartEvent::AuthFailed)
            .transition(RestartEvent::Recovered);
        assert_eq!(recovered, waiting);
        assert_eq!(
            recovered.transition(RestartEvent::Tick(
                start + Duration::from_secs(600),
                QUIET_WINDOW
            )),
            RestartState::Ready {
                reason: Forced::RenewalDeadline,
                requested_at: Some(start)
            }
        );
    }

    #[test]
    fn option_b_a_failed_hook_blocks_even_after_the_quiet_window() {
        let (_home, mut gate, idle) = setup();
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::Renewal, i64::MAX, start));
        File::create(gate.directory.join("hook-error")).unwrap();
        assert!(
            !gate.check_at(
                &idle,
                Cause::Renewal,
                i64::MAX,
                start + Duration::from_secs(600)
            ),
            "failed hook evidence must not become eligible after ten minutes"
        );
    }

    #[test]
    fn option_b_completed_quiet_retains_expiry_alert_until_the_child_restarts() {
        for cause in [Cause::Renewal, Cause::Failover] {
            let (_home, mut gate, idle) = setup();
            let start = Instant::now();
            assert!(!gate.check_at(&idle, cause, i64::MAX, start));
            assert!(gate.check_at(&idle, cause, i64::MAX, start + Duration::from_secs(600)));
            // A later token read, restart budget or candidate selection may still defer.
            for (remaining, stage) in [(300_000, "warn"), (-1, "blocked")] {
                for _ in 0..2 {
                    assert!(gate.check_at(
                        &idle,
                        cause,
                        now() + remaining,
                        start + Duration::from_secs(601)
                    ));
                }
                let status: Value = serde_json::from_slice(
                    &private_read(&gate.directory.join("restart-status.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(
                    status["stage"], stage,
                    "quiet eligibility must not clear expiry attention"
                );
                assert_eq!(status["attention_required"], true);
            }
            let rows: Vec<Value> = std::fs::read_to_string(
                gate.home.join(".claudectl/server/restart-decisions.jsonl"),
            )
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
            assert_eq!(rows.iter().filter(|row| row["stage"] == "warn").count(), 1);
            assert_eq!(
                rows.iter().filter(|row| row["stage"] == "blocked").count(),
                1
            );
        }
    }

    #[test]
    fn an_idle_hook_only_session_starts_a_new_quiet_window() {
        let (_home, mut gate, idle) = setup();
        assert!(!gate.check(&idle, Cause::Renewal, now() + 600_000));
        let status: Value = serde_json::from_slice(
            &private_read(&gate.directory.join("restart-status.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(status["reason"], "quiet_window");
    }

    #[test]
    fn every_deferred_session_warns_before_expiry_and_stays_blocked_after_it() {
        for cause in [Cause::Renewal, Cause::Failover] {
            let (_home, mut gate, mut idle) = setup();
            for session in ["first", "second"] {
                idle.session = Some(session.into());
                for (remaining, stage) in
                    [(600_000, "deferred"), (300_000, "warn"), (-1, "blocked")]
                {
                    for _ in 0..2 {
                        assert!(!gate.check(&idle, cause, now() + remaining));
                    }
                    let status: Value = serde_json::from_slice(
                        &private_read(&gate.directory.join("restart-status.json")).unwrap(),
                    )
                    .unwrap();
                    assert_eq!(status["session_id"], session);
                    assert_eq!(status["reason"], "quiet_window");
                    assert_eq!(status["stage"], stage);
                    assert_eq!(status["attention_required"], stage != "deferred");
                }
            }
            let rows: Vec<Value> = std::fs::read_to_string(
                gate.home.join(".claudectl/server/restart-decisions.jsonl"),
            )
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
            assert_eq!(rows.len(), 6, "unchanged polls must not count twice");
            for session in ["first", "second"] {
                let alerts: Vec<_> = rows
                    .iter()
                    .filter(|row| row["session_id"] == session && row["stage"] == "warn")
                    .collect();
                assert_eq!(
                    alerts.len(),
                    1,
                    "every deferred session needs its expiry warning"
                );
                assert_eq!(alerts[0]["metric"]["labels"]["stage"], "warn");
                assert_eq!(alerts[0]["metric"]["value"], 1);
            }
        }
    }

    #[test]
    fn workload_changes_update_status_without_recounting_the_same_deferral_stage() {
        let (_home, mut gate, mut idle) = setup();
        for cause in [Cause::Renewal, Cause::Failover] {
            for since in [Some(1), None, Some(2)] {
                idle.since = since;
                assert!(!gate.check(&idle, cause, now() + 600_000));
                let status: Value = serde_json::from_slice(
                    &private_read(&gate.directory.join("restart-status.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(status["restart_deferred_total"], 1);
                assert_eq!(
                    status["reason"],
                    if since.is_some() {
                        "quiet_window"
                    } else {
                        "running_turn"
                    }
                );
            }
        }
        let rows =
            std::fs::read_to_string(gate.home.join(".claudectl/server/restart-decisions.jsonl"))
                .unwrap();
        assert_eq!(
            rows.lines()
                .filter(|line| serde_json::from_str::<Value>(line).unwrap()["event"]
                    == "restart_deferred")
                .count(),
            1
        );
        assert!(rows.lines().any(|line| {
            let row: Value = serde_json::from_str(line).unwrap();
            row["event"] == "restart_skipped" && row["metric"].is_null()
        }));
        assert!(!gate.check(&idle, Cause::Failover, now() + 300_000));
        let rows =
            std::fs::read_to_string(gate.home.join(".claudectl/server/restart-decisions.jsonl"))
                .unwrap();
        assert_eq!(
            rows.lines()
                .filter(|line| serde_json::from_str::<Value>(line).unwrap()["event"]
                    == "restart_deferred")
                .count(),
            2,
            "warning still creates its own alert"
        );
    }

    #[test]
    fn busy_valid_warn_and_expired_decisions_preserve_work_and_count_once() {
        let (_home, mut gate, mut idle) = setup();
        idle.since = None;
        for expiry in [now() + 600_000, now() + 200_000, now() - 1] {
            assert!(!gate.check(&idle, Cause::Renewal, expiry));
            assert!(!gate.check(&idle, Cause::Renewal, expiry));
        }
        let text =
            std::fs::read_to_string(gate.home.join(".claudectl/server/restart-decisions.jsonl"))
                .unwrap();
        let rows: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["stage"], "deferred");
        assert_eq!(rows[1]["stage"], "warn");
        assert_eq!(rows[2]["stage"], "blocked");
        let status: Value = serde_json::from_slice(
            &private_read(&gate.directory.join("restart-status.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(status["restart_deferred_total"], 3);
    }

    #[test]
    fn a_revoked_token_cannot_override_a_running_turn() {
        let (_home, mut gate, mut idle) = setup();
        idle.since = None;
        idle.auth_failed = Some(now());
        assert!(!gate.check(&idle, Cause::Failover, now() + 600_000));
        let status: Value = serde_json::from_slice(
            &private_read(&gate.directory.join("restart-status.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(status["stage"], "blocked");
        assert_eq!(status["cause"], "failover");
    }

    #[test]
    fn a_stale_hold_survives_and_does_not_hold_another_run() {
        let (_home, mut gate, idle) = setup();
        let path = hold_path(&gate.home, &gate.directory).unwrap();
        atomic(
            &path,
            &Hold {
                run: "run-gate".into(),
                reason: "FLT-553 prod".into(),
                owner_pid: 2_000_000_000,
                owner_started: "gone".into(),
                at: 0,
                alias: "work".into(),
            },
        )
        .unwrap();
        assert!(!gate.check(&idle, Cause::Renewal, now() + 600_000));
        assert!(path.exists());
        let other = gate.directory.with_file_name("run-other");
        private_dir(&other).unwrap();
        let mut other_gate = Gate::new(&gate.home, &other, gate.pid, "work");
        assert_eq!(hold_reason(&gate.home, &other).unwrap(), None);
        assert!(!other_gate.check(&idle, Cause::Renewal, now() + 600_000));
    }

    #[test]
    fn an_explicit_hold_blocks_restarts_and_throttles_named_notices() {
        for (cause, pending_replacement, first_check_seconds, notices) in [
            (Cause::AuthRecovery, false, 0, 2),
            (Cause::Renewal, true, 0, 2),
            (Cause::AuthRecovery, true, 300, 2),
        ] {
            let (_home, mut gate, mut idle) = setup();
            if cause == Cause::AuthRecovery {
                idle.auth_failed = Some(now());
            }
            let path = hold_path(&gate.home, &gate.directory).unwrap();
            atomic(
                &path,
                &Hold {
                    run: "run-gate".into(),
                    reason: "FLT-726 production step".into(),
                    owner_pid: gate.pid,
                    owner_started: process_start(gate.pid).unwrap(),
                    at: 0,
                    alias: "work".into(),
                },
            )
            .unwrap();
            let saved = std::fs::read(&path).unwrap();
            let start = Instant::now();
            if pending_replacement {
                gate.request_at(Cause::Renewal, start, now() + 240_000);
            }
            assert!(!gate.check_at(
                &idle,
                cause,
                i64::MAX,
                start + Duration::from_secs(first_check_seconds)
            ));
            idle.since = None;
            for seconds in [599, 600, 600, 1200] {
                assert!(
                    !gate.check_at(&idle, cause, i64::MAX, start + Duration::from_secs(seconds)),
                    "an explicit hold must remain a veto at {seconds}s"
                );
            }
            let records = std::fs::read_to_string(
                gate.home.join(".claudectl/server/restart-decisions.jsonl"),
            )
            .unwrap();
            let events = records
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>();
            assert!(
                events
                    .iter()
                    .all(|event| event["event"] != "restart_forced")
            );
            let blocked = events
                .iter()
                .filter(|event| event["event"] == "restart_blocked_by_hold")
                .collect::<Vec<_>>();
            assert_eq!(blocked.len(), notices);
            assert!(
                blocked
                    .iter()
                    .all(|event| event["hold"]["reason"] == "FLT-726 production step"
                        && event["hold"]["run"] == "run-gate"
                        && event["route"] == "voice_inbox")
            );
            assert_eq!(std::fs::read(&path).unwrap(), saved);
            std::fs::remove_file(path).unwrap();
            assert!(gate.check_at(&idle, cause, i64::MAX, start + Duration::from_secs(1200)));
            gate.signalled(cause, idle.session.as_deref());
        }
    }

    #[test]
    fn unreadable_hold_evidence_defers_instead_of_authorizing_a_restart() {
        let (_home, mut gate, idle) = setup();
        let path = hold_path(&gate.home, &gate.directory).unwrap();
        private_dir(path.parent().unwrap()).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(!gate.check(&idle, Cause::Renewal, now() + 600_000));
    }

    #[test]
    fn a_marker_only_production_step_defers_until_matching_done() {
        let texts = [
            "- w28:t1 [starting] FLT-553 migration\n".to_string(),
            "- w28:t1 [done] FLT-553 migration\n".to_string(),
        ];
        assert!(production_markers("w28:t1", &texts[..1]));
        assert!(!production_markers("w28:t1", &[texts.concat()]));

        let repeated = vec![
            "- w28:t1 [done] FLT-553 migration\n".to_string(),
            "- w28:t1 [starting] FLT-553 migration\n".to_string(),
        ];
        assert!(production_markers("w28:t1", &repeated));

        let other_lane = vec!["- w28:t10 [starting] FLT-553 migration\n".to_string()];
        assert!(!production_markers("w28:t1", &other_lane));
    }

    #[test]
    fn a_queued_hook_defers_restart_admission() {
        let (_home, mut gate, idle) = setup();
        assert!(!gate.check(&idle, Cause::Renewal, now() + 600_000));
        let pending = gate
            .directory
            .join(format!("hook-pending.{}", std::process::id()));
        atomic(&pending, &json!({"pid": std::process::id()})).unwrap();
        assert!(!gate.check(&idle, Cause::Renewal, now() + 600_000));
        let status: Value = serde_json::from_slice(
            &private_read(&gate.directory.join("restart-status.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(status["reason"], "queued_hook");
    }

    #[test]
    fn a_stale_hook_marker_is_removed_but_quiet_starts_fresh() {
        let (_home, mut gate, idle) = setup();
        let mut stale = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = stale.id();
        stale.kill().unwrap();
        stale.wait().unwrap();
        let pending = gate.directory.join(format!("hook-pending.{pid}"));
        atomic(&pending, &json!({"pid": pid})).unwrap();
        assert!(!gate.check(&idle, Cause::Renewal, now() + 600_000));
        assert!(!pending.exists());
    }

    #[test]
    fn a_hook_that_finishes_during_the_scan_is_no_longer_pending() {
        let directory = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let marker = directory.path().join(format!("hook-pending.{pid}"));
        atomic(&marker, &json!({"pid": pid})).unwrap();

        let pending = hook_pending(directory.path(), |observed| {
            assert_eq!(observed, pid);
            // The owner finishes after the scanner read the marker but before cleanup.
            std::fs::remove_file(&marker).unwrap();
            Ok(false)
        });
        assert_eq!(pending.unwrap(), None);
    }

    #[test]
    fn unreadable_marker_sources_fail_closed() {
        let missing = PathBuf::from("/definitely/missing/FLT-553-goal.md");
        assert!(production_markers_from_paths("w28:t1", &[missing]).is_err());
    }

    #[test]
    fn configured_unusable_lane_ids_leave_production_evidence_unknown() {
        use std::os::unix::ffi::OsStringExt;
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("Code/.fleet/voice-between");
        private_dir(&folder).unwrap();
        std::fs::write(
            folder.join("agents-cases-outbox.md"),
            "w28:p1 [starting] FLT-553 migration\n",
        )
        .unwrap();
        let mut cases: Vec<(Option<std::ffi::OsString>, Option<std::ffi::OsString>)> = vec![
            (Some("".into()), None),
            (Some(" ".into()), Some("\t".into())),
            (Some("invalid lane".into()), Some("invalid pane".into())),
            (Some("?".into()), None),
            (Some("w28:p1,".into()), None),
        ];
        cases.push((Some(std::ffi::OsString::from_vec(vec![0xff])), None));
        for (tab, pane) in cases {
            assert!(
                ProductionEvidence::default()
                    .for_environment(home.path(), None, tab, pane)
                    .is_err(),
                "supplied unusable IDs must not be mistaken for a standalone session"
            );
        }
    }

    #[test]
    fn usable_tab_precedence_pane_fallback_and_standalone_behavior_are_preserved() {
        use std::os::unix::ffi::OsStringExt;
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("Code/.fleet/voice-between");
        private_dir(&folder).unwrap();
        std::fs::write(
            folder.join("agents-cases-outbox.md"),
            "w28:p1 [starting] FLT-553 migration\n",
        )
        .unwrap();
        for (tab, pane, open) in [
            (Some("w28:p1"), Some("w28:p2"), true),
            (Some("w28:p2"), Some("w28:p1"), false),
            (Some(" w28:p1 "), Some("w28:p2"), true),
            (None, Some("w28:p1"), true),
            (None, None, false),
        ] {
            assert_eq!(
                ProductionEvidence::default()
                    .for_environment(home.path(), None, tab.map(Into::into), pane.map(Into::into))
                    .unwrap(),
                open
            );
        }
        assert!(
            ProductionEvidence::default()
                .for_environment(
                    home.path(),
                    None,
                    Some(std::ffi::OsString::from_vec(vec![0xff])),
                    Some("w28:p1".into())
                )
                .unwrap()
        );
        let goal = home.path().join("goal.md");
        std::fs::write(&goal, "w28:p1 [starting] FLT-553 migration\n").unwrap();
        assert!(
            ProductionEvidence::default()
                .for_environment(home.path(), Some(goal), None, None)
                .is_err()
        );
    }

    #[test]
    fn blank_tab_uses_the_pane_identity_to_keep_production_steps_open() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("Code/.fleet/voice-between");
        private_dir(&folder).unwrap();
        std::fs::write(
            folder.join("agents-cases-outbox.md"),
            "w28:p1 [starting] FLT-553 migration\n",
        )
        .unwrap();
        for tab in ["", " ", "\t", "invalid lane"] {
            let mut evidence = ProductionEvidence::default();
            assert!(
                evidence
                    .for_environment(home.path(), None, Some(tab.into()), Some("w28:p1".into()))
                    .unwrap(),
                "unusable tab {tab:?} must not hide the pane's open production step"
            );
        }
    }

    #[test]
    fn malformed_lane_alphabet_cannot_hide_a_valid_panes_production_step() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("Code/.fleet/voice-between");
        private_dir(&folder).unwrap();
        std::fs::write(
            folder.join("agents-cases-outbox.md"),
            "w28:p1 [starting] FLT-553 migration\n",
        )
        .unwrap();
        // Include every ASCII byte, plus non-ASCII letters, punctuation and format characters.
        for c in (0..=127)
            .map(char::from)
            .chain(['é', '中', '，', '\u{200b}', '\u{a0}'])
        {
            if "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789:_-./".contains(c) {
                continue;
            }
            let malformed = format!("w28:p1{c}junk");
            assert!(
                ProductionEvidence::default()
                    .for_environment(
                        home.path(),
                        None,
                        Some(malformed.clone().into()),
                        Some("w28:p1".into())
                    )
                    .unwrap(),
                "malformed TAB {malformed:?} must fall back to the protected PANE"
            );
        }
    }

    #[test]
    fn malformed_lane_alphabet_without_usable_fallback_remains_unknown() {
        let home = tempfile::tempdir().unwrap();
        for c in (0..=127)
            .map(char::from)
            .chain(['é', '中', '，', '\u{200b}', '\u{a0}'])
        {
            if "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789:_-./".contains(c) {
                continue;
            }
            let malformed = format!("w28:p1{c}junk");
            for (tab, pane) in [
                (Some(malformed.clone().into()), None),
                (None, Some(malformed.clone().into())),
                (
                    Some(malformed.clone().into()),
                    Some(malformed.clone().into()),
                ),
            ] {
                assert!(
                    ProductionEvidence::default()
                        .for_environment(home.path(), None, tab, pane)
                        .is_err(),
                    "malformed identity {malformed:?} without fallback must remain unknown"
                );
            }
        }
    }

    #[test]
    fn supported_lane_alphabet_and_legacy_and_current_forms_keep_marker_protection() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("Code/.fleet/voice-between");
        private_dir(&folder).unwrap();
        for lane in [
            "w28:t1",
            "w28:p1",
            "t1v",
            "amir-dev/t1v",
            "host.example/t1v",
            "wABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789:tab_ID-2/child.3",
        ] {
            std::fs::write(
                folder.join("agents-cases-outbox.md"),
                format!("{lane} [starting] FLT-553 migration\n"),
            )
            .unwrap();
            for (tab, pane, open) in [
                (Some(lane.to_owned()), Some("other".to_owned()), true),
                (Some(format!(" {lane} ")), None, true),
                (None, Some(lane.to_owned()), true),
                (Some("other".to_owned()), Some(lane.to_owned()), false),
                (None, None, false),
            ] {
                assert_eq!(
                    ProductionEvidence::default()
                        .for_environment(
                            home.path(),
                            None,
                            tab.map(Into::into),
                            pane.map(Into::into)
                        )
                        .unwrap(),
                    open,
                    "lane {lane:?}"
                );
            }
        }
    }

    #[test]
    fn completing_one_step_cannot_clear_another_step_with_the_same_first_word() {
        let home = tempfile::tempdir().unwrap();
        let goal = home.path().join("goal.md");
        let starting = concat!(
            "w28:t1 [starting] FLT-553 migration account-a\n",
            "w28:t1 [starting] FLT-553 migration account-b\n"
        );
        std::fs::write(&goal, starting).unwrap();
        let mut evidence = ProductionEvidence::default();
        assert!(
            evidence
                .for_lane(home.path(), Some(goal.clone()), Some("w28:t1".into()))
                .unwrap()
        );
        let one_done = format!("{starting}w28:t1 [done] FLT-553 migration account-a\n");
        std::fs::write(&goal, &one_done).unwrap();
        assert!(
            evidence
                .for_lane(home.path(), Some(goal.clone()), Some("w28:t1".into()))
                .unwrap(),
            "account-b must remain open after completing account-a"
        );
        std::fs::write(
            &goal,
            format!("{one_done}w28:t1 [done] FLT-553 migration account-b\n"),
        )
        .unwrap();
        assert!(
            !evidence
                .for_lane(home.path(), Some(goal), Some("w28:t1".into()))
                .unwrap()
        );
    }

    #[test]
    fn rewritten_open_marker_history_stays_unknown_across_repeated_samples() {
        for replacement in ["", "w28:t1 [done] FLT-553 migration\n"] {
            let home = tempfile::tempdir().unwrap();
            let folder = home.path().join("Code/.fleet/voice-between");
            private_dir(&folder).unwrap();
            let outbox = folder.join("agents-cases-outbox.md");
            let starting = "w28:t1 [starting] FLT-553 migration\n";
            std::fs::write(&outbox, starting).unwrap();
            let mut evidence = ProductionEvidence::default();
            assert!(
                evidence
                    .for_lane(home.path(), None, Some("w28:t1".into()))
                    .unwrap()
            );
            std::fs::write(&outbox, replacement).unwrap();
            for _ in 0..2 {
                assert!(
                    evidence
                        .for_lane(home.path(), None, Some("w28:t1".into()))
                        .is_err(),
                    "rewrites must not replace the trusted open checkpoint"
                );
            }
            std::fs::write(
                &outbox,
                format!("{starting}w28:t1 [done] FLT-553 migration\n"),
            )
            .unwrap();
            assert!(
                !evidence
                    .for_lane(home.path(), None, Some("w28:t1".into()))
                    .unwrap()
            );
        }
    }

    #[test]
    fn an_observed_unreadable_outbox_cannot_become_optional_by_disappearing() {
        let home = tempfile::tempdir().unwrap();
        let outbox = home
            .path()
            .join("Code/.fleet/voice-between/agents-cases-outbox.md");
        private_dir(&outbox).unwrap(); // A directory cannot be read as marker text.
        let mut evidence = ProductionEvidence::default();
        assert!(
            evidence
                .for_lane(home.path(), None, Some("w28:t1".into()))
                .is_err()
        );
        std::fs::remove_dir(&outbox).unwrap();
        assert!(
            evidence
                .for_lane(home.path(), None, Some("w28:t1".into()))
                .is_err()
        );
        std::fs::write(&outbox, "").unwrap();
        assert!(
            !evidence
                .for_lane(home.path(), None, Some("w28:t1".into()))
                .unwrap()
        );
    }

    #[test]
    fn known_outbox_loss_keeps_production_evidence_unknown_until_history_is_restored() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("Code/.fleet/voice-between");
        private_dir(&folder).unwrap();
        let outbox = folder.join("agents-cases-outbox.md");
        let starting = "w28:t1 [starting] FLT-553 migration\n";
        std::fs::write(&outbox, starting).unwrap();
        let mut evidence = ProductionEvidence::default();
        assert!(
            evidence
                .for_lane(home.path(), None, Some("w28:t1".into()))
                .unwrap()
        );
        std::fs::remove_file(&outbox).unwrap();
        for _ in 0..2 {
            assert!(
                evidence
                    .for_lane(home.path(), None, Some("w28:t1".into()))
                    .is_err(),
                "losing an observed source cannot close its production step"
            );
        }
        std::fs::write(
            &outbox,
            format!("{starting}w28:t1 [done] FLT-553 migration\n"),
        )
        .unwrap();
        assert!(
            !evidence
                .for_lane(home.path(), None, Some("w28:t1".into()))
                .unwrap(),
            "restoring history with an appended matching DONE permits recovery"
        );
    }

    #[test]
    fn historical_done_in_another_source_does_not_clear_a_current_step() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("Code/.fleet/voice-between");
        private_dir(&folder).unwrap();
        std::fs::write(
            folder.join("slack-outbox.md"),
            "2026-11-06T23:00Z w28:t1 [done] FLT-553 migration\n",
        )
        .unwrap();
        let goal = home.path().join("goal.md");
        let starting = "2026-11-07T01:20Z w28:t1 [starting] FLT-553 migration\n";
        std::fs::write(&goal, starting).unwrap();
        assert!(
            production_step_with_lane(home.path(), Some(goal.clone()), Some("w28:t1".into()))
                .unwrap(),
            "an old DONE elsewhere cannot clear this source's newer START"
        );
        std::fs::write(
            &goal,
            format!("{starting}w28:t1 [done] FLT-553 migration\n"),
        )
        .unwrap();
        assert!(
            !production_step_with_lane(home.path(), Some(goal), Some("w28:t1".into())).unwrap(),
            "completion in the same source must retain idle recovery"
        );
    }

    #[test]
    fn unreadable_outbox_discovery_cannot_clear_production_evidence() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("Code/.fleet/voice-between");
        private_dir(&folder).unwrap();
        std::fs::write(
            folder.join("agents-cases-outbox.md"),
            "w28:t1 [starting] FLT-553 migration\n",
        )
        .unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).unwrap();
        let lane = production_step_with_lane(home.path(), None, Some("w28:t1".into()));
        let standalone = production_step_with_lane(home.path(), None, None);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            lane.is_err(),
            "an unreadable outbox must leave evidence unknown"
        );
        assert!(
            !standalone.unwrap(),
            "standalone sessions do not consume lane outboxes"
        );
    }

    #[test]
    fn an_absent_outbox_is_optional_but_a_broken_source_is_not_clear() {
        let home = tempfile::tempdir().unwrap();
        assert!(!production_step_with_lane(home.path(), None, Some("w28:t1".into())).unwrap());
        let folder = home.path().join("Code/.fleet/voice-between");
        private_dir(&folder).unwrap();
        std::os::unix::fs::symlink(
            folder.join("missing-target"),
            folder.join("agents-cases-outbox.md"),
        )
        .unwrap();
        assert!(
            production_step_with_lane(home.path(), None, Some("w28:t1".into())).is_err(),
            "an existing broken source must leave evidence unknown"
        );
    }

    #[test]
    fn outbox_markers_are_considered_without_a_goal_file() {
        let home = tempfile::tempdir().unwrap();
        let outbox = home
            .path()
            .join("Code/.fleet/voice-between/agents-cases-outbox.md");
        std::fs::create_dir_all(outbox.parent().unwrap()).unwrap();
        std::fs::write(&outbox, "- w28:t1 [starting] FLT-553 migration\n").unwrap();
        assert!(production_step_with_lane(home.path(), None, Some("w28:t1".into())).unwrap());
        assert!(production_markers_from_paths("w28:t1", &[outbox]).unwrap());
    }

    #[test]
    fn outboxes_without_a_lane_do_not_block_standalone_sessions() {
        let home = tempfile::tempdir().unwrap();
        let outbox = home
            .path()
            .join("Code/.fleet/voice-between/agents-cases-outbox.md");
        std::fs::create_dir_all(outbox.parent().unwrap()).unwrap();
        std::fs::write(&outbox, "- w28:t1 [starting] FLT-553 migration\n").unwrap();
        assert!(!production_step_with_lane(home.path(), None, None).unwrap());
        assert!(production_step_with_lane(home.path(), None, Some("w28:t1".into())).unwrap());
    }

    #[test]
    fn failed_logging_keeps_admission_closed_without_recounting() {
        let (_home, mut gate, mut idle) = setup();
        idle.since = None;
        std::fs::create_dir(gate.home.join(".claudectl/server/restart-decisions.jsonl")).unwrap();
        assert!(!gate.check(&idle, Cause::Renewal, now() + 600_000));
        idle.since = Some(0);
        assert!(!gate.check(&idle, Cause::Renewal, now() + 600_000));
        assert_eq!(gate.total, 0);
    }

    #[test]
    fn shared_journal_contention_does_not_poison_ordinary_admission() {
        let (_home, mut gate, idle) = setup();
        let journal = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(gate.home.join(".claudectl/server/restart-decisions.jsonl"))
            .unwrap();
        journal.lock().unwrap();
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::Renewal, i64::MAX, start));
        drop(journal);
        assert!(gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(600)
        ));
    }

    #[test]
    fn final_admission_after_quiet_never_waits_for_a_contended_lock() {
        for hook in [true, false] {
            let (_home, mut gate, idle) = setup();
            let cause = Cause::Failover;
            let before = Instant::now() - Duration::from_secs(600);
            assert!(!gate.check_at(&idle, cause, i64::MAX, before));
            assert!(gate.check(&idle, cause, i64::MAX));
            let lock = if hook {
                hook_admission(&gate.directory).unwrap()
            } else {
                admission(&gate.directory).unwrap()
            };
            let (sent, received) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                sent.send(gate.admit(&idle, cause, i64::MAX).is_err())
                    .unwrap();
            });
            let result = received.recv_timeout(Duration::from_secs(1));
            drop(lock);
            worker.join().unwrap();
            assert!(
                matches!(result, Ok(true)),
                "admission waited after its initial quiet check"
            );
        }
    }

    #[test]
    fn failed_logging_retries_only_status_after_storage_recovers() {
        let (_home, mut gate, mut idle) = setup();
        idle.since = None;
        std::fs::create_dir(gate.home.join(".claudectl/server/restart-decisions.jsonl")).unwrap();
        let status = gate.directory.join("restart-status.json");
        std::fs::create_dir(&status).unwrap();
        assert!(!gate.check(&idle, Cause::Renewal, now() + 600_000));
        std::fs::remove_dir(&status).unwrap();
        assert!(!gate.check(&idle, Cause::Renewal, now() + 600_000));
        let value: Value = serde_json::from_slice(&private_read(&status).unwrap()).unwrap();
        assert_eq!(value["reason"], "evidence_unknown");
        assert_eq!(value["stage"], "blocked");
        assert_eq!(gate.total, 0);
    }

    fn journal_rows(gate: &Gate) -> Vec<Value> {
        std::fs::read_to_string(gate.home.join(".claudectl/server/restart-decisions.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn events<'a>(rows: &'a [Value], event: &str) -> Vec<&'a Value> {
        rows.iter().filter(|row| row["event"] == event).collect()
    }

    fn written_status(gate: &Gate) -> Value {
        serde_json::from_slice(&private_read(&gate.directory.join("restart-status.json")).unwrap())
            .unwrap()
    }

    fn assert_no_stray_tempfiles(gate: &Gate) {
        for directory in [gate.directory.clone(), gate.home.join(".claudectl/server")] {
            for entry in std::fs::read_dir(directory).unwrap() {
                let name = entry.unwrap().file_name();
                assert!(
                    !name.to_string_lossy().starts_with(".tmp"),
                    "stray tempfile {name:?}"
                );
            }
        }
    }

    #[test]
    fn status_write_failure_recovers_without_reappending_the_journal() {
        // FLT-2609 incident: the journal append succeeded, then the status write hit ENOSPC.
        let (_home, mut gate, mut idle) = setup();
        idle.since = None;
        let status = gate.directory.join("restart-status.json");
        std::fs::create_dir(&status).unwrap();
        assert!(!gate.check(&idle, Cause::Renewal, i64::MAX));
        assert!(!gate.check(&idle, Cause::Renewal, i64::MAX));
        let rows = journal_rows(&gate);
        assert_eq!(events(&rows, "restart_deferred").len(), 1);
        assert_eq!(
            rows.len(),
            1,
            "a broken status store must not spam the journal"
        );
        assert_eq!(gate.total, 1);

        std::fs::remove_dir(&status).unwrap();
        assert!(!gate.check(&idle, Cause::Renewal, i64::MAX));
        let value = written_status(&gate);
        assert_eq!(value["reason"], "running_turn");
        assert_eq!(value["stage"], "deferred");
        assert_eq!(value["attention_required"], false);
        assert_eq!(value["restart_deferred_total"], 1);
        let rows = journal_rows(&gate);
        assert_eq!(
            events(&rows, "restart_deferred").len(),
            1,
            "no duplicate deferral"
        );
        let recovered = events(&rows, "restart_journal_recovered");
        assert_eq!(recovered.len(), 1);
        assert!(recovered[0]["uncertain_event"].is_null());
        assert_eq!(
            recovered[0]["metric"]["name"],
            "claudectl_restart_journal_recovered_total"
        );
        assert_eq!(gate.total, 1);

        // Admission and journal recording resume on the same child.
        idle.since = Some(0);
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::Renewal, i64::MAX, start));
        assert_eq!(events(&journal_rows(&gate), "restart_skipped").len(), 1);
        assert!(gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(600)
        ));
        assert_eq!(written_status(&gate)["deferred"], false);
        assert_eq!(
            events(&journal_rows(&gate), "restart_journal_recovered").len(),
            1
        );
        assert_no_stray_tempfiles(&gate);
    }

    #[test]
    fn journal_write_failure_recovers_only_after_both_stores_are_writable() {
        let (_home, mut gate, mut idle) = setup();
        idle.since = None;
        let journal = gate.home.join(".claudectl/server/restart-decisions.jsonl");
        let status = gate.directory.join("restart-status.json");
        std::fs::create_dir(&journal).unwrap();
        std::fs::create_dir(&status).unwrap();
        assert!(!gate.check(&idle, Cause::Renewal, i64::MAX));

        // Status alone recovering is not recovery: stay blocked and closed.
        std::fs::remove_dir(&status).unwrap();
        for _ in 0..3 {
            assert!(!gate.check(&idle, Cause::Renewal, i64::MAX));
            let value = written_status(&gate);
            assert_eq!(value["reason"], "evidence_unknown");
            assert_eq!(value["stage"], "blocked");
            assert_eq!(value["attention_required"], true);
        }
        // Even a clear workload cannot open admission while the journal is broken.
        idle.since = Some(0);
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::Renewal, i64::MAX, start));
        assert!(!gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(600)
        ));
        assert_eq!(gate.total, 0);

        std::fs::remove_dir(&journal).unwrap();
        idle.since = None;
        assert!(!gate.check(&idle, Cause::Renewal, i64::MAX));
        let rows = journal_rows(&gate);
        assert_eq!(
            rows.len(),
            1,
            "only the recovery marker: the uncertain append is not retried"
        );
        assert_eq!(rows[0]["event"], "restart_journal_recovered");
        assert_eq!(rows[0]["uncertain_event"], "restart_deferred");
        assert_eq!(rows[0]["run"], "run-gate");
        let value = written_status(&gate);
        assert_eq!(value["reason"], "running_turn");
        assert_eq!(value["stage"], "deferred");
        assert_eq!(value["attention_required"], false);
        assert_eq!(value["restart_deferred_total"], 0);
        assert_eq!(gate.total, 0);

        // Later ticks neither re-probe nor re-append the consumed transition.
        assert!(!gate.check(&idle, Cause::Renewal, i64::MAX));
        assert_eq!(journal_rows(&gate).len(), 1);

        idle.since = Some(0);
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::Renewal, i64::MAX, start));
        assert_eq!(events(&journal_rows(&gate), "restart_skipped").len(), 1);
        assert!(gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(600)
        ));
        assert_no_stray_tempfiles(&gate);
    }

    #[test]
    fn a_persistence_gap_restarts_the_quiet_window() {
        let (_home, mut gate, idle) = setup();
        let status = gate.directory.join("restart-status.json");
        let _ = std::fs::remove_file(&status);
        std::fs::create_dir(&status).unwrap();
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::Failover, i64::MAX, start));
        assert!(!gate.check_at(&idle, Cause::Failover, i64::MAX, start + QUIET_WINDOW));

        // Workload was not sampled while persistence was broken.
        std::fs::remove_dir(&status).unwrap();
        let recovered = start + QUIET_WINDOW + Duration::from_secs(1);
        assert!(
            !gate.check_at(&idle, Cause::Failover, i64::MAX, recovered),
            "an unobserved gap must not count as quiet"
        );
        assert_eq!(written_status(&gate)["reason"], "quiet_window");
        assert!(gate.check_at(&idle, Cause::Failover, i64::MAX, recovered + QUIET_WINDOW));
    }

    #[test]
    fn a_failed_write_restarts_the_quiet_window_even_if_storage_recovers_at_once() {
        let (_home, mut gate, idle) = setup();
        let status = gate.directory.join("restart-status.json");
        let _ = std::fs::remove_file(&status);
        std::fs::create_dir(&status).unwrap();
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::Failover, i64::MAX, start));
        std::fs::remove_dir(&status).unwrap();
        let recovered = start + QUIET_WINDOW + Duration::from_secs(1);
        assert!(!gate.check_at(&idle, Cause::Failover, i64::MAX, recovered));
        assert!(gate.check_at(&idle, Cause::Failover, i64::MAX, recovered + QUIET_WINDOW));
    }

    #[test]
    fn the_recovery_marker_starts_on_a_fresh_line_after_a_torn_append() {
        let (_home, mut gate, mut idle) = setup();
        idle.since = None;
        let journal = gate.home.join(".claudectl/server/restart-decisions.jsonl");
        std::fs::create_dir(&journal).unwrap();
        assert!(!gate.check(&idle, Cause::Renewal, i64::MAX));

        // A short append can leave an unterminated fragment behind.
        std::fs::remove_dir(&journal).unwrap();
        std::fs::write(&journal, br#"{"event":"restart_sk"#).unwrap();
        assert!(!gate.check(&idle, Cause::Renewal, i64::MAX));
        let text = std::fs::read_to_string(&journal).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], r#"{"event":"restart_sk"#);
        let marker: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(marker["event"], "restart_journal_recovered");
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn an_observation_after_recovery_restores_the_live_status() {
        let (_home, mut gate, mut idle) = setup();
        idle.limited = Some(("same-session".into(), 0));
        let status = gate.directory.join("restart-status.json");
        let _ = std::fs::remove_file(&status);
        std::fs::create_dir(&status).unwrap();
        assert!(!gate.check(&idle, Cause::Failover, i64::MAX));

        std::fs::remove_dir(&status).unwrap();
        assert!(gate.can_confirm_limit(&idle, 0, i64::MAX));
        let live = written_status(&gate);
        assert_eq!(live["reason"], "quiet_window");
        assert_eq!(live["attention_required"], false);
        assert_eq!(
            events(&journal_rows(&gate), "restart_journal_recovered").len(),
            1
        );
    }

    #[test]
    fn an_invalid_run_identity_never_adds_recovery_markers() {
        let (fixture, _gate, mut idle) = setup();
        let directory = fixture
            ._home
            .path()
            .join(".claudectl/server/sessions/not_a_run");
        private_dir(&directory).unwrap();
        let mut gate = Gate::new(fixture._home.path(), &directory, fixture.child.id(), "work");
        idle.since = None;
        for _ in 0..3 {
            assert!(!gate.check(&idle, Cause::Renewal, i64::MAX));
        }
        assert!(events(&journal_rows(&gate), "restart_journal_recovered").is_empty());
    }

    #[test]
    fn forced_renewal_keeps_precedence_while_persistence_is_broken() {
        let (_home, mut gate, mut idle) = setup();
        idle.since = None;
        std::fs::create_dir(gate.home.join(".claudectl/server/restart-decisions.jsonl")).unwrap();
        std::fs::create_dir(gate.directory.join("restart-status.json")).unwrap();
        let start = Instant::now();
        let expires = now();
        gate.request_at(Cause::Renewal, start, expires);
        assert!(!gate.check_at(&idle, Cause::Renewal, expires, start));
        assert!(gate.log_error.is_some());
        assert!(gate.check_at(
            &idle,
            Cause::Renewal,
            expires,
            start + Duration::from_secs(600)
        ));
        assert_eq!(gate.total, 0);
    }

    #[test]
    fn unreadable_exit_intent_stays_closed_and_recovers_with_its_session_directory() {
        let (_home, mut gate, idle) = setup();
        let intent = gate.directory.join("session-end-intent.1");
        atomic(&intent, &json!({"at":now(),"session_id":idle.session})).unwrap();
        std::fs::write(&intent, b"{").unwrap();
        let status = gate.directory.join("restart-status.json");
        std::fs::create_dir(&status).unwrap();
        let start = Instant::now();
        assert!(!gate.check_at(&idle, Cause::Renewal, i64::MAX, start));
        std::fs::remove_dir(&status).unwrap();
        // Persistence recovers, but unknown exit intent still keeps admission closed.
        assert!(!gate.check_at(&idle, Cause::Renewal, i64::MAX, start));
        assert_eq!(written_status(&gate)["reason"], "exit_intent_unknown");
        std::fs::remove_file(&intent).unwrap();
        assert!(!gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(1)
        ));
        assert_eq!(written_status(&gate)["reason"], "quiet_window");
        assert!(gate.check_at(
            &idle,
            Cause::Renewal,
            i64::MAX,
            start + Duration::from_secs(601)
        ));
        let rows = journal_rows(&gate);
        assert!(events(&rows, "recovery_failed").is_empty());
        assert_eq!(events(&rows, "restart_deferred").len(), 1);
        let recovered = events(&rows, "restart_journal_recovered");
        assert_eq!(recovered.len(), 1);
        assert!(recovered[0]["uncertain_event"].is_null());
        assert_no_stray_tempfiles(&gate);
    }

    #[test]
    fn a_nonurgent_exit_intent_probe_failure_stays_closed_without_a_recovery_alert() {
        let (_home, mut gate, idle) = setup();
        let directory = gate.directory.clone();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o555)).unwrap();

        assert!(!gate.check(
            &idle,
            Cause::Renewal,
            now() + 2 * super::super::renew::EXPIRY_MARGIN_MS,
        ));

        let rows = journal_rows(&gate);
        assert!(
            events(&rows, "recovery_failed").is_empty(),
            "a far-ahead renewal probe failure must not create a voice alert"
        );
        assert_eq!(status_reason(&gate), "exit_intent_unknown");
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn an_expired_exit_intent_probe_failure_still_reports_recovery_failure() {
        let (_home, mut gate, idle) = setup();
        let directory = gate.directory.clone();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o555)).unwrap();

        assert!(!gate.check(&idle, Cause::Renewal, now() - 1));

        let rows = journal_rows(&gate);
        let failures = events(&rows, "recovery_failed");
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0]["reason"], "session_end_intent");
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn recovery_marker_is_reappended_to_a_replaced_active_journal() {
        let (_home, mut gate, idle) = setup();
        let journal_path = gate.home.join(".claudectl/server/restart-decisions.jsonl");
        let mut stale = open_restart_journal(&gate.home).unwrap();
        let marker = json!({
            "at": now(),
            "event": "restart_journal_recovered",
            "run": "run-gate",
            "session_id": idle.session,
            "failed_at": 1,
            "uncertain_event": "restart_deferred",
            "metric": {"name": "claudectl_restart_journal_recovered_total", "value": 1}
        });
        assert_eq!(write_restart_line(&mut stale, &marker).unwrap(), 0);
        stale.sync_data().unwrap();
        let rotated = journal_path.with_extension("jsonl.rotated");
        std::fs::rename(&journal_path, rotated).unwrap();
        std::fs::File::create(&journal_path).unwrap();
        gate.log_error = Some(LogFailure {
            at: 1,
            uncertain_event: Some("restart_deferred"),
        });
        gate.unsynced_marker = Some(PendingJournalMarker {
            file: stale,
            record: marker,
        });

        assert!(!gate.check(&idle, Cause::Renewal, i64::MAX));

        let rows = journal_rows(&gate);
        assert_eq!(events(&rows, "restart_journal_recovered").len(), 1);
        assert!(gate.log_error.is_none());
    }

    #[test]
    fn task_file_descriptor_names_exclude_helpers_and_include_unlinked_logs() {
        let uid = unsafe { libc::geteuid() };
        let root = std::env::temp_dir().canonicalize().unwrap();
        let path = root.join(format!("claude-{uid}/project/tasks/monitor.output"));
        assert!(is_task_output(&path));
        assert!(is_task_output(Path::new(&format!(
            "{} (deleted)",
            path.display()
        ))));
        assert!(!is_task_output(Path::new("pipe:[123]")));
        assert!(!is_task_output(Path::new("/dev/null")));
        assert!(!is_task_output(
            &root.join("unrelated/tasks/monitor.output")
        ));
        assert!(!is_task_output(
            &root.join(format!("claude-{uid}/project/tasks/monitor.txt"))
        ));
    }

    fn task_output() -> (tempfile::TempDir, File) {
        let uid = unsafe { libc::geteuid() };
        let root = std::env::temp_dir().join(format!("claude-{uid}"));
        std::fs::create_dir_all(&root).unwrap();
        let scratch = tempfile::Builder::new()
            .prefix("flt553-")
            .tempdir_in(root)
            .unwrap();
        let tasks = scratch.path().join("tasks");
        std::fs::create_dir(&tasks).unwrap();
        let file = File::create(tasks.join("fixture.output")).unwrap();
        (scratch, file)
    }

    #[test]
    fn native_descriptor_reader_distinguishes_tasks_from_mcp_stdio() {
        let (_scratch, file) = task_output();
        let mut child = Command::new("/bin/sleep")
            .arg("10")
            .stdout(file)
            .spawn()
            .unwrap();
        let task = task_descriptors(&[child.id()]);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(task.unwrap());
        let mut helper = Command::new("/bin/sleep")
            .arg("10")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let task = task_descriptors(&[helper.id()]);
        helper.kill().unwrap();
        helper.wait().unwrap();
        assert!(!task.unwrap());
    }
}

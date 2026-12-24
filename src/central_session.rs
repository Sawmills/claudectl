//! One server account per Claude process. The process keeps the host Claude config (its
//! conversations, skills, hooks and trust) and receives only a server access token in
//! CLAUDE_CODE_OAUTH_TOKEN. The token cannot change inside a running Claude (see
//! experiments/settings-renewal/host-config.py). Authentication recovery skips quiet timing after a rejected grant.
//! Renewal waits for quiet up to its deadline. Explicit holds and unknown SessionEnd intent
//! veto every automatic restart.
//! `session.json` records its expiry.
#[cfg(unix)]
use super::build_snapshot::{BuildSnapshot, copy_executable, make_bundle_removable};
use super::*;
use crate::exec;
use std::{ffi::OsString, process::Command};

pub struct Session {
    home: PathBuf,
    directory: tempfile::TempDir,
    _lease: File,
    account: Account,
    current: Access,
    /// Token renewal state for supervisors (the capacity guard): on, off with a reason, or
    /// renewing. The guard leaves expiry to `server run` and skips a renewing session.
    renewal: String,
}

impl Drop for Session {
    fn drop(&mut self) {
        use std::io::ErrorKind::{DirectoryNotEmpty, NotFound};

        let dir = self.directory.path();
        #[cfg(unix)]
        let _admission = super::restart_gate::teardown_admission(dir);
        // Retire the cached status under the owner lease even if a late rename
        // interrupts recursive removal.
        let _ = std::fs::remove_file(dir.join("restart-status.json"));
        for _ in 0..3 {
            match remove_session_directory(dir) {
                Err(e) if matches!(e.kind(), NotFound | DirectoryNotEmpty) && dir.exists() => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
    }
}

fn remove_session_directory(directory: &Path) -> std::io::Result<()> {
    let removed = std::fs::remove_dir_all(directory);
    #[cfg(unix)]
    if removed
        .as_ref()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
        && std::fs::symlink_metadata(directory)?.is_dir()
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
        make_bundle_removable(directory)?;
        return std::fs::remove_dir_all(directory);
    }
    removed
}

/// The Claude settings file for `dir`: every hook event the renewal monitor reads runs
/// `hook server hook <dir>`.
fn write_hook_settings(dir: &Path, hook: &Path) -> Result<PathBuf> {
    let quote = |path: &Path| format!("'{}'", path.display().to_string().replace('\'', "'\\''"));
    let command = format!("{} server hook {}", quote(hook), quote(dir));
    let entry = json!([{"hooks": [{"type": "command", "command": command}]}]);
    let end =
        json!([{"hooks": [{"type": "command", "command": format!("{command} --session-end")}]}]);
    let settings = dir.join("hooks.json");
    atomic(
        &settings,
        &json!({"hooks": {"SessionStart": entry, "UserPromptSubmit": entry,
            "Stop": entry, "StopFailure": entry, "Notification": entry, "SessionEnd": end}}),
    )?;
    Ok(settings)
}

/// Report Claude hook events on a native hc terminal without the legacy hook context.
#[cfg(unix)]
pub(super) fn report_native_status(event: &Value) {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    let has_env = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let legacy_hook = std::env::var("HERDR_ENV").as_deref() == Ok("1")
        && has_env("HERDR_SOCKET_PATH")
        && has_env("HERDR_PANE_ID");
    let subagent = event["agent_id"].as_str().is_some_and(|id| !id.is_empty());
    if legacy_hook || !has_env("HC_TERMINAL_ID") || subagent {
        return;
    }
    let Some(socket) = std::env::var_os("HC_TERMINAL_SOCKET") else {
        return;
    };
    if !std::fs::metadata(PathBuf::from(socket)).is_ok_and(|meta| meta.file_type().is_socket()) {
        return;
    }
    let state = match (
        event["hook_event_name"].as_str(),
        event["notification_type"].as_str(),
    ) {
        (Some("SessionStart"), _) | (Some("Notification"), Some("idle_prompt")) => "idle",
        (Some("UserPromptSubmit"), _) => "working",
        (Some("Stop"), _) => "done",
        (Some("StopFailure"), _) => "error",
        _ => return,
    };
    // Claude captures hook stdout. The controlling terminal carries the report to hc.
    if let Ok(mut terminal) = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/tty")
    {
        let frame = format!("\x1b]7501;state={state}:app=claude-code\x1b\\");
        Foreground::with_sigttou_blocked(|| {
            // SAFETY: the fd belongs to this terminal. Both calls only read process state.
            let owns_terminal = unsafe { libc::tcgetpgrp(terminal.as_raw_fd()) == libc::getpgrp() };
            owns_terminal && terminal.write_all(frame.as_bytes()).is_ok()
        });
    }
}
impl Session {
    pub fn new(paths: &Paths, account: &Account, access: Access) -> Result<Self> {
        validate(account, &access)?;
        if account.account_id.len() != 64
            || !account.account_id.bytes().all(|c| c.is_ascii_hexdigit())
        {
            bail!("invalid server account identifier");
        }
        let sessions = root(paths).join("sessions");
        private_dir(&sessions)?;
        retire_expired_sessions(&sessions)?;
        let directory = tempfile::Builder::new()
            .prefix("run-")
            .tempdir_in(&sessions)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lease = options.open(directory.path().join("owner.lock"))?;
        lease.try_lock()?;
        let session = Self {
            home: paths.home.clone(),
            directory,
            _lease: lease,
            account: account.clone(),
            current: access,
            renewal: "on".into(),
        };
        session.write()?;
        Ok(session)
    }
    pub fn directory(&self) -> &Path {
        self.directory.path()
    }
    fn write(&self) -> Result<()> {
        atomic(
            &self.directory.path().join("lease.json"),
            &json!({"expires_at":self.current.expires_at}),
        )?;
        // Only the token's digest: a nested run proves an inherited token is this
        // session's own (`own_session_token`) without the token on disk.
        atomic(
            &self.directory.path().join("token.sha256"),
            &sha256_hex(self.current.access_token.as_bytes()),
        )?;
        // No token here: the alias, account and expiry only.
        atomic(&self.directory.path().join("session.json"), &self.status())
    }
    fn status(&self) -> serde_json::Value {
        json!({"alias":self.account.alias,"account_id":self.account.account_id,
            "expires_at":self.current.expires_at,"pid":std::process::id(),
            "renewal":self.renewal,"restart_gate_version":if cfg!(unix) {1} else {0}})
    }
    /// Record the renewal state for supervisors.
    pub(super) fn set_renewal(&mut self, state: &str) -> Result<()> {
        self.renewal = state.into();
        self.write()
    }
    fn check_successor(&self, access: &Access, rejected: bool) -> Result<()> {
        validate(&self.account, access)?;
        if !super::renew::usable_successor(
            (&self.current.revision, self.current.expires_at),
            (&access.revision, access.expires_at),
            rejected,
            now(),
        ) {
            bail!("the new token is not a usable replacement for the held grant");
        }
        Ok(())
    }
    /// A short-lived successor may expire while the old child saves. Observe this
    /// account again using the ordinary retry interval, with the terminal interruptible.
    #[cfg(unix)]
    fn renew_after_stop(
        &mut self,
        access: Access,
        rejected: bool,
        mut observe: impl FnMut(&str) -> Result<Access>,
        attempt: &mut super::restart_gate::RecoveryAttempt,
    ) -> Result<Option<i32>> {
        use super::restart_gate::RecoveryFailure;
        let timing = super::renew::timing();
        let interval = Duration::from_millis((timing.retry_ms as u64).max(timing.tick_ms));
        let mut admitted = Some(access);
        let mut next_observation = Instant::now();
        loop {
            if let Some(signal) = exec::signals::stop_request() {
                attempt.disarm();
                return Ok(Some(signal));
            }
            let remaining = next_observation.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                std::thread::sleep(remaining.min(Duration::from_millis(100)));
                continue;
            }
            let was_admitted = admitted.is_some();
            let grant = admitted
                .take()
                .map_or_else(|| observe(&self.account.account_id), Ok);
            let failure = match grant {
                Ok(grant) if self.check_successor(&grant, rejected).is_ok() => {
                    self.current = grant;
                    self.write()?;
                    return Ok(None);
                }
                Ok(_) if was_admitted => continue, // Reobserve the account immediately.
                Ok(_) => RecoveryFailure::UnusableReplacement,
                Err(_) => RecoveryFailure::Observe,
            };
            attempt.record_failure(failure);
            next_observation = Instant::now() + interval;
        }
    }
    pub(super) fn revision(&self) -> &str {
        &self.current.revision
    }
    pub(super) fn account(&self) -> &Account {
        &self.account
    }
    /// Hook settings that use the hook copy of `previous` (moved here): a failover keeps the
    /// claudectl the session started with, even when the installed one changed since.
    #[cfg(unix)]
    pub(super) fn adopt_hook(&self, previous: &Session) -> Result<PathBuf> {
        let hook = self.directory().join("claudectl-hook");
        std::fs::rename(previous.directory().join("claudectl-hook"), &hook)?;
        write_hook_settings(self.directory(), &hook)
    }
    /// Claude settings that only register the renewal hooks. The hook runs a private copy of
    /// this claudectl, so an upgrade during the session cannot break it.
    #[cfg(unix)]
    pub(super) fn hook_settings(&self) -> Result<PathBuf> {
        let hook = self.directory().join("claudectl-hook");
        copy_executable(&std::env::current_exe()?, &hook)?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o500))?;
        }
        write_hook_settings(self.directory(), &hook)
    }
    pub fn expires_at(&self) -> i64 {
        self.current.expires_at
    }
    pub fn command(&self, program: &Path, args: &[OsString]) -> Result<Command> {
        let mut command = Command::new(program);
        exec::prefer_lane_bin(&mut command, &self.home).context("cannot build session PATH")?;
        command.args(args);
        for (name, _) in std::env::vars_os() {
            if name.to_str().is_some_and(exec::is_scrubbed_env) {
                command.env_remove(name);
            }
        }
        // The host config stays; the server token outranks the host login for this process
        // only, and Claude never stores or refreshes it.
        command.env_remove(exec::CONFIG_DIR_ENV);
        command.env("CLAUDE_CODE_OAUTH_TOKEN", &self.current.access_token);
        command.env("DISABLE_AUTOUPDATER", "1");
        // Names this session, so a nested `server run` can prove the token above is this
        // live session's own and not one a user set (`own_session_token`).
        command.env(SERVER_RUN_ENV, self.directory());
        Ok(command)
    }
}

fn retire_expired_sessions(sessions: &Path) -> Result<()> {
    for entry in std::fs::read_dir(sessions)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || !entry.file_name().to_string_lossy().starts_with("run-")
        {
            continue;
        }
        let path = entry.path();
        let lock_path = path.join("owner.lock");
        if !std::fs::symlink_metadata(&lock_path).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let owner = match OpenOptions::new().read(true).write(true).open(lock_path) {
            Ok(file) => file,
            Err(_) => continue,
        };
        if owner.try_lock().is_err() {
            continue;
        }
        let lease = private_read(&path.join("lease.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if lease
            .as_ref()
            .and_then(|v| v.get("expires_at"))
            .and_then(Value::as_i64)
            .is_some_and(|expiry| expiry <= now())
        {
            remove_session_directory(&path)?;
        }
    }
    Ok(())
}

fn validate(account: &Account, access: &Access) -> Result<()> {
    if account.provider != "anthropic"
        || access.provider != "anthropic"
        || access.account_id != account.account_id
        || access.identity != account.identity
        || access.user_id.is_empty()
        || access.access_token.is_empty()
        || access.expires_at <= now()
        || access.generation == 0
        || access.revision.is_empty()
        || !access.scopes.iter().any(|s| s == "user:inference")
    {
        bail!("access grant does not match the selected account or is expired");
    }
    Ok(())
}
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// True when `token` is the token a live `server run` session gave its Claude: `marker`
/// names a session directory under this user's private sessions root, that session still
/// holds its lease, and the token's digest matches the one it recorded. A marker alone
/// proves nothing: anyone can set an environment variable.
pub(super) fn own_session_token(
    paths: &Paths,
    marker: Option<&std::ffi::OsStr>,
    token: Option<&std::ffi::OsStr>,
) -> bool {
    let (Some(marker), Some(token)) = (marker, token) else {
        return false;
    };
    let Ok(sessions) = root(paths).join("sessions").canonicalize() else {
        return false;
    };
    let Ok(dir) = Path::new(marker).canonicalize() else {
        return false;
    };
    if dir.parent() != Some(sessions.as_path()) {
        return false;
    }
    // The owner holds this lock for the session's whole life: a free lock is no session.
    let live = std::fs::File::open(dir.join("owner.lock"))
        .is_ok_and(|lock| matches!(lock.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
    let recorded = std::fs::read(dir.join("token.sha256"))
        .ok()
        .and_then(|b| serde_json::from_slice::<String>(&b).ok());
    live && token
        .to_str()
        .is_some_and(|t| recorded == Some(sha256_hex(t.as_bytes())))
}

fn preflight(paths: &Paths, cwd: &Path, args: &[OsString]) -> Result<()> {
    // A nested run inside a live session inherits that session's token; it may pass. Any
    // other inherited credential is refused.
    let own = own_session_token(
        paths,
        std::env::var_os(SERVER_RUN_ENV).as_deref(),
        std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN").as_deref(),
    );
    let inherited = std::env::vars_os().map(|(name, _)| name);
    preflight_with(paths, cwd, args, own, inherited)
}

/// `preflight` for the given inherited variable names; `own` is `own_session_token`.
fn preflight_with(
    paths: &Paths,
    cwd: &Path,
    args: &[OsString],
    own: bool,
    inherited: impl IntoIterator<Item = OsString>,
) -> Result<()> {
    for name in inherited {
        if own && name == "CLAUDE_CODE_OAUTH_TOKEN" {
            continue;
        }
        if name == exec::CONFIG_DIR_ENV || name.to_str().is_some_and(exec::is_scrubbed_env) {
            let name = name.to_string_lossy();
            bail!(
                "inherited credential or routing override: {name}\nTry: unset {name}; then run the command again"
            );
        }
    }
    for arg in args {
        if let Some(flag) = arg.to_str().and_then(|a| {
            ["--setting-sources", "--bare"]
                .into_iter()
                .find(|flag| a == *flag || a.starts_with(&format!("{flag}=")))
        }) {
            bail!(
                "launch argument overrides account isolation: {flag}\nTry: run again without {flag} (server run sets the Claude settings itself)"
            );
        }
    }
    exec::check_settings(cwd, &paths.home, &exec::managed_settings_dir())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // The child keeps the host config, so the host user settings load too: check them with
    // the same rules (no credential, endpoint or helper override of the server token).
    exec::check_user_settings(&paths.home).map_err(|e| anyhow::anyhow!("{e}"))
}
/// Set in a `server run` child to its session directory (see `own_session_token`).
pub const SERVER_RUN_ENV: &str = "CLAUDECTL_SERVER_RUN";

pub(super) fn program(path: &Path) -> Result<PathBuf> {
    let program = resolve_program_candidate(path)?;
    #[cfg(unix)]
    shim::refuse_resolved_shim(&program)?;
    Ok(program)
}

/// Shared by preflight and execution. A shim is returned only for the caller to refuse.
pub(super) fn resolve_program_candidate(path: &Path) -> Result<PathBuf> {
    if path.components().count() > 1 {
        let program = path.canonicalize()?;
        if !std::fs::metadata(&program)?.is_file() {
            bail!(
                "Claude executable must be a regular file: {}",
                path.display()
            );
        }
        #[cfg(unix)]
        if shim::is_dotfiles_wrapper(&program) {
            bail!(
                "{} is a dotfiles wrapper; pass --claude /path/to/real/claude",
                path.display()
            );
        }
        return Ok(program);
    }
    let search = std::env::var_os("PATH").unwrap_or_default();
    let mut candidates = std::env::split_paths(&search).map(|dir| dir.join(path));
    #[cfg(unix)]
    let first = {
        let mut seen_shim = None;
        let found = candidates.find_map(|p| {
            if !shim::is_executable(&p) {
                return None;
            }
            if path == Path::new("claude") && shim::is_shim(&p) {
                seen_shim.get_or_insert(p);
                return None;
            }
            Some(p)
        });
        // Preserve the specific refusal when the only matches were shims.
        found.or(seen_shim)
    };
    #[cfg(not(unix))]
    let first = candidates.find(|p| p.is_file());
    let program = first
        .context(
            "Claude executable not found on PATH\nTry: claudectl run --claude /path/to/claude",
        )?
        .canonicalize()?;
    #[cfg(unix)]
    if path == Path::new("claude") && shim::is_dotfiles_wrapper(&program) {
        let native = dirs::home_dir()
            .map(|home| home.join(".local/bin/claude"))
            .into_iter()
            .chain(candidates)
            .find(|p| shim::has_native_executable_header(p))
            .context("no native Claude build found behind the dotfiles wrapper; pass --claude /path/to/real/claude")?;
        return Ok(native.canonicalize()?);
    }
    Ok(program)
}
#[cfg(unix)]
/// A private copy of the Claude build, made once before any server call. Its hash is what is
/// checked, recorded and run, whatever happens to the source afterwards.
struct Build {
    _directory: tempfile::TempDir,
    snapshot: BuildSnapshot,
    digest: String,
}
#[cfg(unix)]
fn snapshot_build(paths: &Paths, binary: &Path) -> Result<Build> {
    let builds = root(paths).join("builds");
    private_dir(&builds)?;
    // A launch killed during its check (Ctrl-C, a closed tab) leaves its copy behind: remove
    // copies whose launch is gone, keep those of launches still waiting or checking.
    for entry in std::fs::read_dir(&builds)? {
        let path = entry?.path();
        let pid = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("build-"))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<i32>().ok());
        if let Some(pid) = pid
            && pid > 0
            && unsafe { libc::kill(pid, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
    let directory = tempfile::Builder::new()
        .prefix(&format!("build-{}-", std::process::id()))
        .tempdir_in(&builds)?;
    let snapshot = BuildSnapshot::for_session(binary, directory.path())?;
    let digest = snapshot.digest()?;
    Ok(Build {
        _directory: directory,
        snapshot,
        digest,
    })
}
#[cfg(unix)]
/// The build `server run` will execute, qualified on first use; nothing touches the server
/// before it passes.
fn qualified_build(
    paths: &Paths,
    binary: &Path,
    harness: impl FnOnce(&Path, &str) -> Result<bool>,
) -> Result<Build> {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        bail!("server-account sessions support Linux and macOS");
    }
    let build = snapshot_build(paths, binary)?;
    super::qualify::ensure(paths, &build.snapshot.executable(), &build.digest, harness)?;
    Ok(build)
}

/// The saved terminal modes of a session with a terminal, restored before a relaunch.
#[cfg(unix)]
struct Terminal {
    saved: libc::termios,
    /// The terminal device: its access time is the last input (as `w` reports idle time).
    path: Option<PathBuf>,
}
#[cfg(unix)]
impl Terminal {
    fn save() -> Option<Self> {
        // SAFETY: isatty, tcgetattr and ttyname only read terminal state into local memory.
        unsafe {
            if libc::isatty(libc::STDIN_FILENO) != 1 {
                return None;
            }
            let mut saved: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut saved) != 0 {
                return None;
            }
            let name = libc::ttyname(libc::STDIN_FILENO);
            let path = (!name.is_null()).then(|| {
                use std::os::unix::ffi::OsStrExt;
                PathBuf::from(std::ffi::OsStr::from_bytes(
                    std::ffi::CStr::from_ptr(name).to_bytes(),
                ))
            });
            Some(Self { saved, path })
        }
    }
    /// Put the terminal back as it was before Claude ran: line modes, then the screen modes a
    /// full-screen program may leave on (bracketed paste, focus and mouse reports, the
    /// alternate screen, a hidden cursor).
    fn restore(&self) {
        use std::io::Write;
        // SAFETY: tcsetattr reads the saved modes; claudectl owns the foreground again here.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.saved);
        }
        let mut out = std::io::stdout();
        let _ = out.write_all(
            b"\x1b[?2004l\x1b[?1004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1049l\x1b[?25h\r\n",
        );
        let _ = out.flush();
    }
}

#[cfg(unix)]
enum RestartKind {
    /// A newer token of the same account (SAW-12610).
    Renew(Access),
    /// The account is at a usage limit (SAW-12693) or needs a login (FLT-2535), as `why`
    /// says: the session moves to `account`. `interrupted`: the last turn failed, so the
    /// resumed session continues it.
    Failover {
        account: Account,
        access: Access,
        why: &'static str,
        interrupted: bool,
    },
}
#[cfg(unix)]
struct Restart {
    kind: RestartKind,
    session_id: String,
    cause: super::restart_gate::Cause,
    revisions: super::restart_gate::Revisions,
    /// Whether the stopped child was itself launched while the auth-recovery nudge cap was active.
    continuation_cap: bool,
    /// Whether this restart is authentication recovery, including an auth-driven failover.
    auth_recovery: bool,
}
#[cfg(unix)]
impl Restart {
    fn with_current_session(mut self, current: Option<&str>) -> Option<Self> {
        if matches!(&self.kind, RestartKind::Renew(_)) {
            self.session_id = current?.to_owned();
        }
        Some(self)
    }
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum ContinuationDecision {
    Sent(&'static str),
    Skipped(&'static str),
}

#[cfg(unix)]
impl ContinuationDecision {
    fn sent(self) -> bool {
        matches!(self, Self::Sent(_))
    }

    fn reason(self) -> &'static str {
        match self {
            Self::Sent(reason) | Self::Skipped(reason) => reason,
        }
    }
}

#[cfg(unix)]
fn next_auth_recovery_cap(
    previous: bool,
    decision: ContinuationDecision,
    successful_stop: bool,
) -> bool {
    if successful_stop {
        false
    } else {
        previous || decision.sent()
    }
}
/// Failover state that outlives one Claude process of the run.
#[cfg(unix)]
#[derive(Clone, Default)]
struct Failover {
    /// Accounts this run already left.
    tried: Vec<String>,
    /// When this run failed over (its own budget, apart from renewals).
    moved_at: Vec<i64>,
}
#[cfg(unix)]
impl Failover {
    /// Counted at each use: a long session gets its budget back.
    fn last_hour(&self) -> usize {
        let recent = |at: &&i64| now() - **at < 3_600_000;
        self.moved_at.iter().filter(recent).count()
    }
}
#[cfg(unix)]
#[derive(Default)]
struct Outcome {
    /// Set only after the monitor itself sent SIGTERM for a renewal.
    restart: Option<Restart>,
    /// Also used to drain hooks that finish while the old process group is stopping.
    activity: Activity,
    /// A renewal state change to record (for example, hooks missing).
    note: Option<String>,
    /// A failover notice for stderr once Claude no longer owns the terminal.
    notice: Option<String>,
}
#[cfg(unix)]
impl Outcome {
    fn restart_after_teardown(&mut self, directory: &Path) -> Result<bool> {
        // All descendants have stopped. Salvage the last conversation even from a
        // damaged workload log. Native exit intent has its own durable record.
        let _ = read_new_events(&directory.join("events"), &mut self.activity);
        let idle = &self.activity.idle;
        let pending = super::renew::session_end_intent(directory, idle)?;
        if pending.max(idle.ended.map(|(intent, _)| intent)) == Some(super::renew::SessionEnd::Stop)
        {
            return Ok(false);
        }
        self.restart = self
            .restart
            .take()
            .and_then(|restart| restart.with_current_session(idle.session.as_deref()));
        Ok(self.restart.is_some())
    }
}

/// Watches one Claude process and publishes workload/expiry status. Authentication recovery
/// skips quiet timing. Both recovery and renewal have a workload deadline.
#[cfg(unix)]
struct Monitor {
    client: Client,
    paths: Paths,
    account: Account,
    directory: PathBuf,
    held_revision: String,
    held_expires_at: i64,
    pid: u32,
    renewable: bool,
    recovery_resume: bool,
    recovery_failure_reported: bool,
    restarts: usize,
    tty: Option<PathBuf>,
    /// The session.json content, to mark the session renewing before SIGTERM.
    status: serde_json::Value,
    /// Failover state when this run may move accounts.
    failover: Option<Failover>,
    crons: Option<super::crons::Recovery>,
}
/// Where the monitor is with the latest `rate_limit` turn failure.
#[cfg(unix)]
#[derive(Default)]
struct Pending {
    /// The failure (by its time) that is done: switched, a throttle, given up, or no room.
    handled: Option<i64>,
    last_read: i64,
    deadline: super::failover::Deadline,
    /// Shown when Claude exits: why the session did not move.
    notice: Option<String>,
    /// How many token reads in a row said that the held account may need a login.
    login_losses: u32,
    /// The earliest next attempt to leave an account that needs a login.
    login_retry_at: i64,
    /// Like `notice`, until a renewed login gives the session a usable token.
    login_notice: Option<String>,
}
#[cfg(unix)]
impl Pending {
    fn token_failed(&mut self, error: &anyhow::Error) {
        self.login_losses = if may_need_login(error) {
            self.login_losses.saturating_add(1)
        } else {
            0
        };
    }
    /// One answer is not enough: the server also gives it for a short provider failure, and
    /// the account reads as not ready while the server refreshes it.
    fn login_lost(&self) -> bool {
        self.login_losses >= 2
    }
}
/// Fold the events appended to `path` since the last read into the activity. A missing log
/// before the first event is no error. Salvage valid metadata after damaged records so
/// auth failure and session exit remain visible; corruption blocks ordinary admission.
#[cfg(unix)]
fn read_new_events(path: &Path, activity: &mut Activity) -> std::io::Result<()> {
    activity.idle.incomplete_history |= path
        .with_file_name("hook-error")
        .try_exists()
        .unwrap_or(true);
    read_event_batch(path, activity).inspect_err(|_| activity.idle.incomplete_history = true)
}

#[cfg(unix)]
fn read_event_batch(path: &Path, activity: &mut Activity) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && activity.offset == 0
                && !activity.idle.incomplete_history =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let mut failure = None;
    if file.metadata()?.len() < activity.offset {
        activity.offset = 0;
        failure = Some(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "hook log truncated",
        ));
    }
    file.seek(SeekFrom::Start(activity.offset))?;
    let mut chunk = Vec::new();
    file.read_to_end(&mut chunk)?;
    let mut consumed = 0;
    let mut valid_records = String::new();
    for line in chunk.split_inclusive(|byte| *byte == b'\n') {
        if !line.ends_with(b"\n") {
            failure = Some(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "incomplete hook record",
            ));
            break;
        }
        consumed += line.len();
        let record = serde_json::from_slice::<Value>(line);
        let valid = record.as_ref().is_ok_and(|record| {
            record["at"].as_i64().is_some()
                && record["event"].as_str().is_some()
                && (record["event"] == "SessionEnd"
                    || record["session_id"]
                        .as_str()
                        .is_some_and(|id| !id.is_empty()))
        });
        if !valid {
            failure = Some(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid hook record",
            ));
            continue;
        }
        valid_records.push_str(std::str::from_utf8(line).map_err(std::io::Error::other)?);
    }
    activity.offset += consumed as u64;
    // A damaged record in this batch may have named a different conversation.
    // Preserve every explicit exit, including those salvaged after the damage.
    activity.idle.incomplete_history |= failure.is_some();
    if !valid_records.is_empty() {
        let events = super::renew::parse_events(&valid_records);
        activity.seen_start |= events
            .iter()
            .any(|(_, e)| matches!(e, super::renew::Event::SessionStart(_)));
        activity.successful_stops = activity.successful_stops.saturating_add(
            events
                .iter()
                .filter(|(_, e)| matches!(e, super::renew::Event::Stop))
                .count() as u64,
        );
        super::renew::fold(&mut activity.idle, &events);
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(())
}

/// Whether the Claude that wrote `events` reported any session (its start or a turn).
#[cfg(unix)]
fn session_started(events: &Path) -> bool {
    std::fs::read_to_string(events).is_ok_and(|text| {
        super::renew::parse_events(&text).iter().any(|(_, e)| {
            matches!(
                e,
                super::renew::Event::SessionStart(_) | super::renew::Event::Session(_)
            )
        })
    })
}

/// What the monitor knows about Claude's activity, read incrementally.
#[cfg(unix)]
#[derive(Default)]
struct Activity {
    offset: u64,
    idle: super::renew::Idle,
    seen_start: bool,
    successful_stops: u64,
    terminal_input_at: Option<i64>,
    terminal_input_unknown: bool,
}
#[cfg(unix)]
impl Monitor {
    /// Fold the hook events appended since the last read into the activity.
    fn read_events(&self, activity: &mut Activity) -> std::io::Result<()> {
        // A healthy writer's in-progress append must not look like damaged evidence.
        let _admission = super::restart_gate::try_admission(&self.directory).map_err(|error| {
            error
                .downcast::<std::io::Error>()
                .unwrap_or_else(std::io::Error::other)
        })?;
        read_new_events(&self.directory.join("events"), activity)
    }
    /// The decision inputs from the current activity, terminal and process group. Without a
    /// server token, the server side equals the held one.
    fn inputs<'a>(
        &'a self,
        activity: &'a mut Activity,
        timing: &super::renew::Timing,
        server: Option<&'a Access>,
    ) -> super::renew::Inputs<'a> {
        let tty_idle_ms = self.tty.as_ref().map(|path| {
            std::fs::metadata(path)
                .and_then(|m| m.accessed())
                .ok()
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |at| now() - at.as_millis() as i64)
        });
        super::renew::Inputs {
            now: now(),
            held_revision: &self.held_revision,
            held_expires_at: self.held_expires_at,
            server_revision: server.map_or(&self.held_revision, |a| &a.revision),
            server_expires_at: server.map_or(self.held_expires_at, |a| a.expires_at),
            idle: &activity.idle,
            idle_after_ms: timing.idle_after_ms,
            tty_gate_ms: timing.tty_idle_ms,
            tty_idle_ms,
            restarts_last_hour: self.restarts,
        }
    }
}

#[cfg(unix)]
fn continuation_decision(
    activity: &Activity,
    continuation_cap: bool,
    directory: &Path,
) -> ContinuationDecision {
    if directory.join("hook-error").exists() {
        return ContinuationDecision::Skipped("hook_error");
    }
    if activity.idle.incomplete_history {
        return ContinuationDecision::Skipped("unknown_state");
    }
    if activity.terminal_input_unknown {
        return ContinuationDecision::Skipped("unknown_state");
    }
    match std::fs::read(directory.join("restart-status.json")) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            // The gate deliberately retains attention for the transient admitted
            // restart_pending state. Every other attention state is a user veto.
            Ok(status)
                if status["attention_required"] == true
                    && status["reason"] != "restart_pending" =>
            {
                return ContinuationDecision::Skipped("attention_required");
            }
            Ok(_) => {}
            Err(_) => return ContinuationDecision::Skipped("unknown_state"),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return ContinuationDecision::Skipped("unknown_state"),
    }
    let Some(auth_failed_at) = activity.idle.auth_failed else {
        return ContinuationDecision::Skipped("not_interrupted");
    };
    if activity
        .terminal_input_at
        .is_some_and(|input_at| input_at > auth_failed_at)
    {
        return ContinuationDecision::Skipped("new_terminal_input");
    }
    if !activity.idle.turn_failed() {
        return ContinuationDecision::Skipped("not_interrupted");
    }
    if activity.idle.auth_failed_interrupted != Some(true) {
        return ContinuationDecision::Skipped("unknown_state");
    }
    if continuation_cap {
        return ContinuationDecision::Skipped("repeat_auth_failure_cap");
    }
    ContinuationDecision::Sent("interrupted_turn")
}
#[cfg(unix)]
impl Monitor {
    fn check_crons(&mut self, finished: bool) -> Result<()> {
        let Some(recovery) = self.crons.take() else {
            return Ok(());
        };
        let report = match recovery.check(&self.directory, finished) {
            Ok(None) => {
                self.crons = Some(recovery);
                return Ok(());
            }
            Ok(Some(report)) => report,
            Err(_) => "cron recovery unverified: transcript evidence unavailable".into(),
        };
        super::crons::log_notice(&self.paths.home, &self.directory, &report)
    }
    fn watch(mut self, stopped: std::sync::mpsc::Receiver<()>) -> Outcome {
        self.watch_with(stopped, super::renew::timing(), |_| {}, |_| Instant::now())
    }
    fn watch_with(
        &mut self,
        stopped: std::sync::mpsc::Receiver<()>,
        timing: super::renew::Timing,
        init_gate: impl FnOnce(&mut super::restart_gate::Gate),
        admission_time: impl Fn(super::restart_gate::Cause) -> Instant,
    ) -> Outcome {
        use super::renew;
        struct StopChild(u32);
        impl Drop for StopChild {
            fn drop(&mut self) {
                unsafe {
                    libc::kill(-(self.0 as i32), libc::SIGTERM);
                }
            }
        }
        let _stop_child = StopChild(self.pid);
        let started = now();
        let mut outcome = Outcome::default();
        let mut last_usage = 0;
        let mut usage_worker: Option<std::thread::JoinHandle<()>> = None;
        let mut last_check = 0;
        let mut activity = Activity::default();
        let mut was_recovering = false;
        let mut renewal_was_open = false;
        let mut next_access: Option<Access> = None;
        let mut checked_auth = None;
        let mut checked_at = 0;
        let mut cached_revision: Option<String> = None;
        let mut current_revision: Option<String> = None;
        let mut signalled_at: Option<Instant> = None;
        let mut no_session_reported = false;
        let mut replacement_backoff: Option<Instant> = None;
        let mut last_successful_stops = 0;
        let mut sent: Option<Restart> = None;
        let mut pending = Pending::default();
        let mut cron_log_error = None;
        let mut gate = super::restart_gate::Gate::new(
            &self.paths.home,
            &self.directory,
            self.pid,
            &self.account.alias,
        )
        .with_terminal(self.tty.clone());
        init_gate(&mut gate);
        while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            stopped.recv_timeout(Duration::from_millis(timing.tick_ms))
        {
            let wrapper_stopping = exec::signals::stop_request() == Some(libc::SIGTERM);
            if sent.is_some() || wrapper_stopping {
                // A user stop and an owned restart both give the leader time to save.
                // Only an owned stop carries a restart into the post-exit drain.
                let since = signalled_at.get_or_insert_with(Instant::now);
                if since.elapsed() >= exec::STOP_GRACE && !exec::has_exited(self.pid) {
                    if unsafe { libc::kill(self.pid as i32, libc::SIGKILL) } != 0 {
                        if let Some(restart) = &sent {
                            gate.failed(
                                &activity.idle,
                                restart.cause,
                                super::restart_gate::RecoveryFailure::Signal,
                            );
                        } else {
                            outcome.note =
                                Some("could not stop child after wrapper termination".into());
                        }
                    }
                    signalled_at = Some(Instant::now());
                }
                continue;
            }
            if let Err(error) = self.check_crons(false) {
                // Stderr is Claude's terminal until it exits. Defer only the log failure.
                cron_log_error = Some(format!("could not record cron recovery: {error:#}"));
            }
            if usage_worker
                .as_ref()
                .is_some_and(|worker| worker.is_finished())
            {
                let _ = usage_worker.take().map(|worker| worker.join());
            }
            if usage_worker.is_none() && now() - last_usage >= 300_000 {
                let client = self.client.clone();
                let account_id = self.account.account_id.clone();
                let path = usage_path(&self.paths, &client.connection, &account_id);
                // Optional usage I/O must never hold recovery or child shutdown.
                usage_worker = std::thread::Builder::new()
                    .name("session-usage".into())
                    .spawn(move || {
                        if let Ok(usage) = client.usage(&account_id, false) {
                            let _ = atomic(&path, &usage);
                        }
                    })
                    .ok();
                last_usage = now();
            }
            if !self.renewable {
                continue;
            }
            let events = self.read_events(&mut activity);
            let events_failed = events
                .as_ref()
                .is_err_and(|error| error.kind() != std::io::ErrorKind::WouldBlock);
            gate.revisions(
                &self.held_revision,
                cached_revision.as_deref(),
                current_revision.as_deref(),
                self.held_expires_at,
                activity.idle.auth_failed,
            );
            if events_failed || self.directory.join("hook-error").exists() {
                outcome.note = Some("off: hook evidence unavailable".into());
                gate.unknown(
                    &activity.idle,
                    super::restart_gate::Cause::Renewal,
                    self.held_expires_at,
                );
            }
            let recovering = activity.idle.auth_failed.is_some();
            let token_dead = renew::held_token_dead(&self.inputs(&mut activity, &timing, None));
            if activity.idle.session.is_none() {
                let timed_out = now() - started > timing.hooks_wait_ms;
                gate.awaiting_session = !timed_out && events.is_ok() && activity.offset == 0;
                if token_dead && !no_session_reported {
                    gate.failed(
                        &activity.idle,
                        if recovering {
                            super::restart_gate::Cause::AuthRecovery
                        } else {
                            super::restart_gate::Cause::Renewal
                        },
                        super::restart_gate::RecoveryFailure::NoSession,
                    );
                    no_session_reported = true;
                }
                gate.check(
                    &activity.idle,
                    if recovering {
                        super::restart_gate::Cause::AuthRecovery
                    } else {
                        super::restart_gate::Cause::Renewal
                    },
                    self.held_expires_at,
                );
                if timed_out {
                    outcome.note = Some("off: no hook events".into());
                }
                continue;
            }
            no_session_reported = false;
            if activity.idle.ended.is_some() || exec::signals::stop_request().is_some() {
                continue;
            }
            if activity.successful_stops != last_successful_stops {
                super::restart_gate::recovery_succeeded(
                    &self.directory,
                    activity.idle.session.as_deref(),
                );
                last_successful_stops = activity.successful_stops;
                self.recovery_resume = false;
                self.recovery_failure_reported = false;
            }
            if self.recovery_resume
                && !self.recovery_failure_reported
                && activity.idle.auth_failed.is_some()
            {
                gate.failed(
                    &activity.idle,
                    super::restart_gate::Cause::AuthRecovery,
                    super::restart_gate::RecoveryFailure::ReplacementRejected,
                );
                replacement_backoff =
                    Some(Instant::now() + Duration::from_millis(timing.retry_ms as u64));
                self.recovery_failure_reported = true;
            }
            if replacement_backoff.is_some_and(|until| Instant::now() < until) {
                continue;
            }
            if !recovering {
                gate.recovered();
            }
            let failover_pending = !token_dead
                && self.failover.is_some()
                && activity.idle.limited.as_ref().is_some_and(|(session, at)| {
                    activity.idle.session.as_ref() == Some(session) && pending.handled != Some(*at)
                });
            let mut cause = if recovering {
                super::restart_gate::Cause::AuthRecovery
            } else if failover_pending {
                super::restart_gate::Cause::Failover
            } else {
                super::restart_gate::Cause::Renewal
            };
            gate.request_at(cause, Instant::now(), self.held_expires_at);
            let mut admitted = gate.check_at(
                &activity.idle,
                cause,
                self.held_expires_at,
                admission_time(cause),
            );
            if !pending.login_lost() {
                gate.confirm_login_loss(false);
            }
            let login_pending = pending.login_lost()
                && token_dead
                && self.failover.is_some()
                && now() >= pending.login_retry_at;
            let target = if login_pending {
                self.login_target(&mut activity, &mut gate, &timing, &mut pending)
            } else if failover_pending && let Some((_, failed_at)) = activity.idle.limited.clone() {
                self.failover_target(
                    &mut activity,
                    &mut gate,
                    &timing,
                    &mut pending,
                    failed_at,
                    now,
                )
            } else {
                None
            };
            if let Some((account, access)) = target {
                let cause = super::restart_gate::Cause::Failover;
                match self.stop_for_restart(&mut activity, &mut gate, &timing, cause) {
                    Ok(Some(session_id)) => {
                        signalled_at = Some(Instant::now());
                        sent = Some(Restart {
                            kind: RestartKind::Failover {
                                account,
                                access,
                                why: if login_pending {
                                    super::failover::NEEDS_LOGIN
                                } else {
                                    super::failover::USAGE_LIMIT
                                },
                                interrupted: activity.idle.turn_failed(),
                            },
                            session_id,
                            cause,
                            revisions: gate.recovery_context(),
                            continuation_cap: self.recovery_resume,
                            auth_recovery: activity.idle.auth_failed.is_some(),
                        });
                        continue;
                    }
                    Ok(None) => break,
                    Err(()) => continue,
                }
            }
            // Waiting for an account switch cannot suspend same-account renewal.
            cause = if recovering {
                super::restart_gate::Cause::AuthRecovery
            } else {
                super::restart_gate::Cause::Renewal
            };
            // A weekly failover can skip quiet. Recheck ordinary admission on fallback.
            let near_expiry = !token_dead
                && self.held_expires_at.saturating_sub(now()) <= renew::EXPIRY_MARGIN_MS;
            if failover_pending && near_expiry {
                admitted = gate.check_at(
                    &activity.idle,
                    cause,
                    self.held_expires_at,
                    admission_time(cause),
                );
            }
            let renewal_open = near_expiry && admitted;
            // Observing an unexpired grant cannot rotate it. Read before workload
            // admission so a busy session can discover a pending renewal.
            let interval = if token_dead {
                timing.retry_ms
            } else {
                timing.poll_near_ms.min(timing.poll_far_ms).min(30_000)
            };
            // A timestamp-valid candidate can have been revoked by another holder.
            // A new rejection needs an observation made after that rejection.
            let needs_token = next_access
                .as_ref()
                .is_none_or(|access| access.expires_at <= now());
            let unchecked_auth =
                activity.idle.auth_failed.is_some() && activity.idle.auth_failed != checked_auth;
            let entering_recovery = token_dead && !was_recovering;
            // A short quiet opportunity can end before the next scheduled observation.
            let due = entering_recovery
                || (renewal_open && !renewal_was_open)
                || ((needs_token || unchecked_auth) && now() - last_check >= interval);
            renewal_was_open = renewal_open;
            was_recovering = token_dead;
            if due {
                last_check = now();
                let request_auth = activity.idle.auth_failed;
                cached_revision = next_access.as_ref().map(|access| access.revision.clone());
                gate.revisions(
                    &self.held_revision,
                    cached_revision.as_deref(),
                    current_revision.as_deref(),
                    self.held_expires_at,
                    request_auth,
                );
                let mut access = match self.client.observe(&self.account.account_id) {
                    Ok(access) => {
                        pending.login_losses = 0;
                        access
                    }
                    Err(error) => {
                        pending.token_failed(&error);
                        if token_dead || next_access.is_some() {
                            gate.failed(
                                &activity.idle,
                                cause,
                                super::restart_gate::RecoveryFailure::Observe,
                            );
                        }
                        next_access = None;
                        last_check = now() - interval + timing.retry_ms;
                        continue;
                    }
                };
                if self
                    .read_events(&mut activity)
                    .is_err_and(|error| error.kind() != std::io::ErrorKind::WouldBlock)
                {
                    gate.unknown(&activity.idle, cause, self.held_expires_at);
                }
                if activity.idle.ended.is_some() || exec::signals::stop_request().is_some() {
                    continue;
                }
                if activity.idle.auth_failed.is_some() && activity.idle.auth_failed != request_auth
                {
                    next_access = None;
                    continue;
                }
                // A successful Stop during the request can clear a transient failure.
                let recovering = activity.idle.auth_failed.is_some();
                cause = if recovering {
                    super::restart_gate::Cause::AuthRecovery
                } else {
                    super::restart_gate::Cause::Renewal
                };
                if !recovering {
                    gate.recovered();
                }
                if activity.idle.auth_failed.is_some() && access.revision == self.held_revision {
                    current_revision = Some(access.revision.clone());
                    gate.revisions(
                        &self.held_revision,
                        cached_revision.as_deref(),
                        current_revision.as_deref(),
                        self.held_expires_at,
                        activity.idle.auth_failed,
                    );
                    access = match self
                        .client
                        .acquire(&self.account.account_id, Some(&self.held_revision))
                    {
                        Ok(access) => access,
                        Err(error) => {
                            pending.token_failed(&error);
                            gate.failed(
                                &activity.idle,
                                cause,
                                super::restart_gate::RecoveryFailure::Acquire,
                            );
                            next_access = None;
                            last_check = now() - interval + timing.retry_ms;
                            continue;
                        }
                    };
                    if self
                        .read_events(&mut activity)
                        .is_err_and(|error| error.kind() != std::io::ErrorKind::WouldBlock)
                    {
                        gate.unknown(&activity.idle, cause, self.held_expires_at);
                    }
                }
                current_revision = Some(access.revision.clone());
                gate.revisions(
                    &self.held_revision,
                    cached_revision.as_deref(),
                    current_revision.as_deref(),
                    self.held_expires_at,
                    activity.idle.auth_failed,
                );
                if renew::usable_successor(
                    (&self.held_revision, self.held_expires_at),
                    (&access.revision, access.expires_at),
                    activity.idle.auth_failed.is_some(),
                    now(),
                ) && validate(&self.account, &access).is_ok()
                {
                    next_access = Some(access);
                    self.clear_login_notice(&mut pending);
                    checked_auth = request_auth;
                    checked_at = now();
                } else {
                    if recovering {
                        gate.failed(
                            &activity.idle,
                            cause,
                            super::restart_gate::RecoveryFailure::UnusableReplacement,
                        );
                    }
                    next_access = None;
                }
            }
            let Some(access) = next_access.as_ref() else {
                continue;
            };
            if activity.idle.auth_failed.is_some() && activity.idle.auth_failed != checked_auth {
                continue;
            }
            let inputs = self.inputs(&mut activity, &timing, Some(access));
            if !renew::restart_needed(&inputs) {
                continue;
            }
            let admitted = gate.check(inputs.idle, cause, self.held_expires_at);
            // A read started before quiet opened cannot authorize ordinary renewal.
            // With renewal_was_open still false, the next tick rechecks the grant.
            if !renewal_open && !renew::held_token_dead(&inputs) {
                continue;
            }
            let restart = renew::replacement_ready(&inputs)
                && (gate.forced(cause).is_some()
                    || renew::decide(&inputs) == renew::Decision::Restart);
            if admitted && restart {
                // A hold or long workload wait must not relaunch a superseded snapshot.
                // Freshness has its own 30-second bound, independent of retry cadence.
                if now() - checked_at > 30_000 {
                    next_access = None;
                    last_check = now() - interval;
                    continue;
                }
                match self.stop_for_restart(&mut activity, &mut gate, &timing, cause) {
                    Ok(Some(session_id)) => {
                        signalled_at = Some(Instant::now());
                        sent = Some(Restart {
                            kind: RestartKind::Renew(
                                next_access.take().expect("replacement checked"),
                            ),
                            session_id,
                            cause,
                            revisions: gate.recovery_context(),
                            continuation_cap: self.recovery_resume,
                            auth_recovery: cause == super::restart_gate::Cause::AuthRecovery,
                        });
                    }
                    Ok(None) => break,
                    Err(()) => {}
                }
            }
        }
        // Claude may have ended its session just before our SIGTERM (a /exit while the
        // request ran): that exit is the user's, never a renewal (CX-0119).
        let drain_until = Instant::now() + Duration::from_secs(1);
        loop {
            let read = self.read_events(&mut activity);
            if read.is_ok() || activity.idle.ended.is_some() {
                break;
            }
            if Instant::now() >= drain_until {
                // The child has exited. A complete SessionEnd may already be visible
                // while a surviving hook still holds the admission lock.
                let _ = read_new_events(&self.directory.join("events"), &mut activity);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Err(error) = self.check_crons(true) {
            cron_log_error = Some(format!("could not record cron recovery: {error:#}"));
        }
        if let Some(path) = self.tty.as_ref() {
            match std::fs::metadata(path)
                .and_then(|metadata| metadata.accessed())
                .ok()
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|at| i64::try_from(at.as_millis()).ok())
            {
                Some(at) => activity.terminal_input_at = Some(at),
                None => activity.terminal_input_unknown = true,
            }
        }
        // A pending SessionEnd can still identify this as our shutdown during teardown.
        // The wrapper makes the exit-intent decision after the process group has stopped.
        outcome.restart = sent.filter(|_| exec::signals::stop_request().is_none());
        outcome.activity = activity;
        let notice = pending.login_notice.take().or(pending.notice.take());
        outcome.notice = match (notice, cron_log_error) {
            (Some(notice), Some(error)) => Some(format!("{notice}\n{error}")),
            (notice, error) => notice.or(error),
        };
        outcome
    }
}

#[cfg(unix)]
impl Monitor {
    /// Mark renewing, then SIGTERM Claude, returning the final admitted conversation ID.
    /// None means Claude already exited; Err means admission or signalling failed.
    fn stop_for_restart(
        &self,
        activity: &mut Activity,
        gate: &mut super::restart_gate::Gate,
        timing: &super::renew::Timing,
        cause: super::restart_gate::Cause,
    ) -> std::result::Result<Option<String>, ()> {
        // Deferral must not publish renewing or signal before workload admission.
        // This guard and the locks do not close all input sources.
        let observed_auth = activity.idle.auth_failed;
        if cause != super::restart_gate::Cause::Failover
            && !super::renew::restart_needed(&self.inputs(activity, timing, None))
        {
            return Err(());
        }
        let _admission = gate.admit(&activity.idle, cause, self.held_expires_at)?;
        let forced = gate.forced(cause).is_some();
        if read_new_events(&self.directory.join("events"), activity).is_err()
            || self.directory.join("hook-error").exists()
        {
            gate.unknown(&activity.idle, cause, self.held_expires_at);
            if !forced {
                return Err(());
            }
        }
        let mut inputs = self.inputs(activity, timing, None);
        if cause == super::restart_gate::Cause::Failover {
            inputs.restarts_last_hour = self.failover.as_ref().map_or(0, Failover::last_hour);
        }
        if cause != super::restart_gate::Cause::Failover
            && (!super::renew::restart_needed(&inputs)
                || inputs.idle.auth_failed != observed_auth
                || (cause == super::restart_gate::Cause::AuthRecovery
                    && inputs.idle.auth_failed.is_none()))
        {
            return Err(());
        }
        if (!forced && gate.idle_gate(&inputs, cause).is_err())
            || inputs.idle.session.is_none()
            || inputs.idle.ended.is_some()
            || !gate.check(&activity.idle, cause, self.held_expires_at)
        {
            return Err(());
        }
        let session_id = activity.idle.session.clone().ok_or(())?;
        // Either the hook publishes first and vetoes this stop, or it observes the
        // delivered signal. Only the native "other" reason can describe our shutdown.
        let order = super::restart_gate::signal_order(&self.directory, false).map_err(|error| {
            if !error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
            {
                gate.signal_order_health(false, &activity.idle, cause, self.held_expires_at);
            }
        })?;
        let mut status = self.status.clone();
        status["renewal"] = "renewing".into();
        if atomic(&self.directory.join("session.json"), &status).is_err() {
            gate.failed(
                &activity.idle,
                cause,
                super::restart_gate::RecoveryFailure::StatusPublish,
            );
            if !forced {
                return Err(());
            }
        }
        // This last workload sample still leaves a sample-to-SIGTERM race.
        // Workload observations do not acknowledge prompt handover.
        if !gate.check(&activity.idle, cause, self.held_expires_at) {
            let mut status = self.status.clone();
            status["renewal"] = "on".into();
            let _ = atomic(&self.directory.join("session.json"), &status);
            return Err(());
        }
        // SIGTERM the leader; teardown of the rest of the group follows its exit. A leader
        // that already exited (not yet reaped, so kill would still succeed) left on its own.
        let exited = exec::has_exited(self.pid);
        if exited || exec::signals::stop_request().is_some() {
            let mut status = self.status.clone();
            status["renewal"] = "on".into();
            let _ = atomic(&self.directory.join("session.json"), &status);
            // Keep watching a live, cancelled leader through its save grace.
            return if exited { Ok(None) } else { Err(()) };
        }
        let marked = order.set_len(1).is_ok();
        gate.signal_order_health(marked, &activity.idle, cause, self.held_expires_at);
        if !marked {
            let _ = atomic(&self.directory.join("session.json"), &self.status);
            return Err(());
        }
        if unsafe { libc::kill(self.pid as i32, libc::SIGTERM) } != 0 {
            let _ = order.set_len(0);
            let _ = atomic(&self.directory.join("session.json"), &self.status);
            gate.failed(
                &activity.idle,
                cause,
                super::restart_gate::RecoveryFailure::Signal,
            );
            return Err(());
        }
        drop(order);
        gate.signalled(cause, Some(&session_id));
        Ok(Some(session_id))
    }
    /// The account and token to move to for the limit a turn hit at `failed_at`, once a
    /// fresh usage read confirms it and Claude is idle. None: not yet, or `pending` records
    /// that this failure needs no switch (a throttle, no account with room, or no answer).
    fn failover_target(
        &self,
        activity: &mut Activity,
        gate: &mut super::restart_gate::Gate,
        timing: &super::renew::Timing,
        pending: &mut Pending,
        failed_at: i64,
        clock: impl Fn() -> i64,
    ) -> Option<(Account, Access)> {
        use super::failover::{self, Confirm};
        // Usage observation can establish a weekly limit while quiet is pending.
        // Workload vetoes still precede reads; reservations require full admission.
        if !gate.can_confirm_limit(&activity.idle, failed_at, self.held_expires_at) {
            return None;
        }
        let state = self.failover.as_ref()?;
        let mut inputs = self.inputs(activity, timing, None);
        inputs.restarts_last_hour = state.last_hour();
        inputs.idle_after_ms = 0;
        super::renew::idle_gate(&inputs).ok()?;
        inputs.idle_after_ms = timing.idle_after_ms;
        // Once admission opens, failed reads must not suspend the confirmation bound.
        if gate.check(
            inputs.idle,
            super::restart_gate::Cause::Failover,
            self.held_expires_at,
        ) && gate
            .idle_gate(&inputs, super::restart_gate::Cause::Failover)
            .is_ok()
            && pending.deadline.expired(failed_at, clock())
        {
            pending.handled = Some(failed_at);
            return None;
        }
        if pending.deadline.waiting(failed_at, clock())
            || clock() - pending.last_read < timing.retry_ms
        {
            return None;
        }
        pending.last_read = clock();
        // A fresh read, not this machine's copy: only a current full window is a limit.
        let usage = self.client.usage(&self.account.account_id, false).ok()?;
        let confirmation = failover::confirm_with_clock(&usage, failed_at, &clock);
        gate.confirm_weekly_limit(inputs.idle, &confirmation);
        if !gate.check(
            inputs.idle,
            super::restart_gate::Cause::Failover,
            self.held_expires_at,
        ) || gate
            .idle_gate(&inputs, super::restart_gate::Cause::Failover)
            .is_err()
        {
            return None;
        }
        if pending.deadline.expired(failed_at, clock()) {
            pending.handled = Some(failed_at);
            return None;
        }
        match confirmation {
            Confirm::NotYet => return None,
            Confirm::Throttle => {
                pending.handled = Some(failed_at);
                return None;
            }
            Confirm::Limit { .. } => {}
        }
        let ServerView::Rows(rows) = server_view(&self.paths, false, &[], None) else {
            return None;
        };
        match self.reserve_target(activity, gate, timing, &rows, clock)? {
            failover::Reserved::Taken(_, target) => Some(target),
            failover::Reserved::StaggeredUntil(until) => {
                pending.deadline.wait_until(until);
                None
            }
            failover::Reserved::NotTaken => None,
            failover::Reserved::NoRoom(reasons) => {
                pending.handled = Some(failed_at);
                pending.notice = Some(self.no_room(failover::USAGE_LIMIT, &reasons));
                None
            }
        }
    }
    /// The account to move to when the held token is dead and the server confirms that its
    /// account needs an interactive login. None: not confirmed, busy, or no account now.
    /// The monitor keeps observing the held account, so a renewed login still recovers here.
    fn login_target(
        &self,
        activity: &mut Activity,
        gate: &mut super::restart_gate::Gate,
        timing: &super::renew::Timing,
        pending: &mut Pending,
    ) -> Option<(Account, Access)> {
        use super::failover;
        pending.login_retry_at = now() + timing.retry_ms;
        // The idle gate lets a dead token past the restart budget. A move does not get that.
        if self.failover.as_ref()?.last_hour() >= super::renew::RESTARTS_PER_HOUR {
            return None;
        }
        // A local veto makes the account and usage reads useless.
        if !gate.can_confirm_login_loss(&activity.idle, self.held_expires_at) {
            return None;
        }
        let ServerView::Rows(rows) = server_view(&self.paths, false, &[], None) else {
            return None;
        };
        let confirmed = failover::needs_login(&rows, &self.account.alias);
        gate.confirm_login_loss(confirmed);
        if !confirmed
            || !gate.check(
                &activity.idle,
                super::restart_gate::Cause::Failover,
                self.held_expires_at,
            )
        {
            return None;
        }
        let reserved = self.reserve_target(activity, gate, timing, &rows, now)?;
        if !matches!(reserved, failover::Reserved::NoRoom(_)) {
            self.clear_login_notice(pending);
        }
        match reserved {
            failover::Reserved::Taken(_, target) => Some(target),
            failover::Reserved::StaggeredUntil(until) => {
                pending.login_retry_at = until;
                None
            }
            failover::Reserved::NotTaken => None,
            failover::Reserved::NoRoom(reasons) => {
                pending.login_retry_at = now() + failover::STAGGER_MS;
                pending.login_notice = Some(self.no_room(failover::NEEDS_LOGIN, &reasons));
                None
            }
        }
    }
    /// The account recovered or another one has room: only a usage-limit notice stays.
    fn clear_login_notice(&self, pending: &mut Pending) {
        if pending.login_notice.take().is_some() {
            let mut status = self.status.clone();
            if let Some(notice) = &pending.notice {
                status["failover"] = notice.clone().into();
            }
            let _ = atomic(&self.directory.join("session.json"), &status);
        }
    }
    /// Never printed over Claude's screen: session.json now, stderr at exit.
    fn no_room(&self, why: &str, reasons: &str) -> String {
        let notice = format!(
            "{} {why} and no other account has room now\n{reasons}\nTry: claudectl status",
            self.account.alias
        );
        let mut status = self.status.clone();
        status["failover"] = notice.clone().into();
        let _ = atomic(&self.directory.join("session.json"), &status);
        notice
    }
    /// Take and record an account from `rows`. None: the lock or the record failed.
    fn reserve_target(
        &self,
        activity: &mut Activity,
        gate: &mut super::restart_gate::Gate,
        timing: &super::renew::Timing,
        rows: &[ServerRow],
        clock: impl Fn() -> i64,
    ) -> Option<super::failover::Reserved<(Account, Access)>> {
        let state = self.failover.as_ref()?;
        let session_id = activity.idle.session.clone()?;
        // The record is written before SIGTERM, so sessions that hit the limit together see
        // it. If Claude exits on its own meanwhile, the record stays without a switch (rare;
        // it only spreads the next failovers).
        super::failover::reserve(
            &self.paths,
            rows,
            &self.account.alias,
            &state.tried,
            (&self.directory, &session_id),
            clock,
            |to| {
                let account = self.client.account(to).ok()?;
                // Automatic failover observes the target's current grant. The Engine owns
                // expiry, migration and explicit rotation.
                let access = self.client.observe(&account.account_id).ok()?;
                // Claude still runs: an unusable grant must not cost it its process.
                validate(&account, &access).ok()?;
                // All remote reads have completed. Do not reserve an account for work
                // that became busy during them; the signal still has its final admission.
                let _admission = gate
                    .admit(
                        &activity.idle,
                        super::restart_gate::Cause::Failover,
                        self.held_expires_at,
                    )
                    .ok()?;
                if self.directory.join("hook-error").exists()
                    || read_new_events(&self.directory.join("events"), activity).is_err()
                {
                    gate.unknown(
                        &activity.idle,
                        super::restart_gate::Cause::Failover,
                        self.held_expires_at,
                    );
                    return None;
                }
                let mut inputs = self.inputs(activity, timing, None);
                inputs.restarts_last_hour = state.last_hour();
                if gate
                    .idle_gate(&inputs, super::restart_gate::Cause::Failover)
                    .is_err()
                    || !gate.check(
                        &activity.idle,
                        super::restart_gate::Cause::Failover,
                        self.held_expires_at,
                    )
                {
                    return None;
                }
                Some((account, access))
            },
        )
        .ok()
    }
}

#[cfg(unix)]
pub fn run(
    paths: &Paths,
    client: &Client,
    alias: &str,
    binary: &Path,
    args: &[OsString],
    failover: bool,
) -> Result<i32> {
    let _slot = exec::RunSlot::take().map_err(|error| anyhow::anyhow!("{error}"))?;
    let user_settings = super::settings::LaunchSettings::parse(args)?;
    let args = user_settings.args.as_slice();
    preflight(paths, &std::env::current_dir()?, args)?;
    let service_account = super::service_account::account(client, alias)?;
    let build = qualified_build(paths, &program(binary)?, super::qualify::harness)?;
    let account = match service_account {
        Some(account) => account,
        None => client.account(alias)?,
    };
    // Automatic launches observe the current grant; expiry and pending migration still
    // follow the Engine's rotation path.
    let access = client.observe(&account.account_id)?;
    let mut session = Session::new(paths, &account, access)?;
    // The checked copy itself runs (the rename stays on the same filesystem).
    let mut snapshot = build.snapshot;
    snapshot.move_to(session.directory())?;
    // A one-shot `-p` run is never restarted; an interactive session follows the account's
    // token revision (SAW-12610).
    let renewable = !super::renew::is_one_shot(args);
    let mut hooks = if renewable {
        Some(session.hook_settings()?)
    } else {
        session.set_renewal("off: one-shot run")?;
        None
    };
    let mut settings = user_settings.write(session.directory(), hooks.as_deref())?;
    let terminal = Terminal::save();
    struct Signals;
    impl Drop for Signals {
        fn drop(&mut self) {
            exec::signals::reset();
        }
    }
    exec::signals::install();
    let _signals = Signals;
    let mut launch_args = args.to_vec();
    let mut restarts: Vec<i64> = Vec::new();
    // Failovers have their own budget; they never use up renewals (and the reverse).
    let mut failovers: Vec<i64> = Vec::new();
    let mut tried: Vec<String> = Vec::new();
    // The session the running Claude was relaunched to resume, until its result is known.
    let mut resumed: Option<(
        String,
        super::restart_gate::Cause,
        super::restart_gate::Revisions,
        bool,
    )> = None;
    let mut resume_model = None;
    let mut first = true;
    let mut cron_recovery = None;
    let mut relaunch: Option<super::restart_gate::RecoveryAttempt> = None;
    let mut auth_recovery_cap = false;
    loop {
        if let Some(attempt) = relaunch.as_mut() {
            attempt.at(super::restart_gate::RecoveryFailure::Spawn);
        }
        let (mut command, launch_gate) = super::resume_launch::prepare(&session, first)?;
        if let Some(settings) = &settings {
            command.arg("--settings").arg(settings);
        }
        command.args(&launch_args);
        exec::set_process_group(&mut command);
        // Whether claudectl holds the terminal foreground now (the group to give it back to).
        // SAFETY: tcgetpgrp and getpgrp only read process state.
        let own_group = unsafe {
            let group = libc::getpgrp();
            (terminal.is_some() && libc::tcgetpgrp(libc::STDIN_FILENO) == group).then_some(group)
        };
        if !first {
            exec::take_foreground(&mut command);
        }
        let _ = std::fs::remove_file(session.directory().join("events"));
        super::renew::clear_session_end_intents(session.directory())?;
        if !first {
            // Before spawn: a failed write must not leave a Claude without its monitor.
            session.set_renewal("on")?;
        }
        if let Some(signal) = exec::signals::stop_request() {
            if let Some(mut attempt) = relaunch.take() {
                attempt.disarm();
            }
            return Ok(128 + signal);
        }
        let mut child = command.spawn().context("could not start Claude")?;
        drop(command);
        let mut starting = relaunch.take();
        if let Some(attempt) = &mut starting {
            attempt.disarm();
        }
        let pid = child.id();
        let launch = super::resume_launch::register(pid, launch_gate);
        // A relaunch got the foreground before exec; give it back to claudectl's own group.
        let foreground = if first {
            Foreground::take(pid)
        } else {
            Foreground(own_group)
        };
        let (stop, stopped) = std::sync::mpsc::channel();
        let monitor = Monitor {
            client: client.clone(),
            paths: paths.clone(),
            account: session.account().clone(),
            directory: session.directory().to_path_buf(),
            held_revision: session.revision().to_string(),
            held_expires_at: session.expires_at(),
            pid,
            renewable: hooks.is_some(),
            recovery_resume: auth_recovery_cap,
            recovery_failure_reported: false,
            restarts: restarts
                .iter()
                .filter(|&&at| now() - at < 3_600_000)
                .count(),
            tty: terminal.as_ref().and_then(|t| t.path.clone()),
            status: session.status(),
            failover: (failover && hooks.is_some()).then(|| Failover {
                tried: tried.clone(),
                moved_at: failovers.clone(),
            }),
            crons: cron_recovery.take(),
        };
        let watcher = std::thread::spawn(move || monitor.watch(stopped));
        let waited = exec::wait_exit_no_reap(pid, terminal.is_some());
        let _ = stop.send(());
        let mut outcome = watcher
            .join()
            .map_err(|_| anyhow::anyhow!("session monitor stopped unexpectedly"))?;
        if let Some(restart) = &outcome.restart {
            relaunch = Some(super::restart_gate::RecoveryAttempt::new(
                &paths.home,
                session.directory(),
                &restart.session_id,
                restart.cause,
                restart.revisions.clone(),
            ));
        }
        let descendants = if waited.is_ok() {
            Some(exec::teardown_group(pid))
        } else {
            None
        };
        exec::signals::unwatch();
        drop(foreground);
        let status = child.wait()?;
        waited?;
        if !matches!(
            descendants,
            Some(
                exec::Descendants::None | exec::Descendants::Terminated | exec::Descendants::Killed
            )
        ) {
            bail!("Claude descendants could not be confirmed stopped");
        }
        if exec::signals::stop_request().is_some() {
            if let Some(mut attempt) = relaunch {
                attempt.disarm();
            }
            return Ok(exec::exit_code_of(&status));
        }
        if let Some(launch) = launch {
            use std::os::unix::process::ExitStatusExt;
            if let Err(error) = launch.verify(status.signal().is_some()) {
                if let Some(attempt) = &mut starting {
                    attempt.at(super::restart_gate::RecoveryFailure::Spawn);
                }
                return Err(error).context("could not start Claude");
            }
        }
        if let Some(attempt) = relaunch.as_mut() {
            match outcome.restart_after_teardown(session.directory()) {
                Ok(true) => {}
                Ok(false) => {
                    attempt.disarm();
                    return Ok(exec::exit_code_of(&status));
                }
                Err(_) => {
                    attempt.at(super::restart_gate::RecoveryFailure::SessionEndIntent);
                    return Ok(exec::exit_code_of(&status));
                }
            }
            attempt.at(super::restart_gate::RecoveryFailure::Persist);
        }
        if let Some(note) = &outcome.note {
            session.set_renewal(note)?;
        }
        // Relaunch only after our own SIGTERM; any other exit ends `server run` with the
        // child's code.
        let Some(Restart {
            kind,
            session_id,
            cause,
            revisions,
            continuation_cap,
            auth_recovery,
        }) = outcome.restart
        else {
            if let Some(notice) = &outcome.notice {
                eprintln!("claudectl: {notice}");
            }
            // A relaunch whose resume failed (Claude exited with an error before any session
            // started, as with "No conversation found") must not leave the pane at a shell:
            // say so and start a new session on the same token, once (SAW-12882). A stop by
            // signal, or a code from 128 up (130 is Ctrl-C), is the user's stop: it ends the
            // run as before.
            if let Some((id, cause, revisions, auth_recovery)) = resumed.take()
                && status.code().is_some_and(|code| (1..128).contains(&code))
                && !session_started(&session.directory().join("events"))
            {
                super::restart_gate::recovery_failed(
                    &paths.home,
                    session.directory(),
                    Some(&id),
                    cause,
                    super::restart_gate::RecoveryFailure::Resume,
                    revisions,
                );
                if let Some(terminal) = &terminal {
                    terminal.restore();
                }
                let failed_cause = if auth_recovery {
                    super::restart_gate::Cause::AuthRecovery
                } else {
                    cause
                };
                if super::renew::failed_resume_stops(args, failed_cause) {
                    let recovery =
                        if auth_recovery || cause == super::restart_gate::Cause::AuthRecovery {
                            "authentication recovery"
                        } else {
                            "token renewal"
                        };
                    eprintln!(
                        "claudectl: ERROR: Claude could not resume original session {id} (exit code {}). \
                         Automatic {recovery} stopped; use /resume {id} on the same account.",
                        exec::exit_code_of(&status)
                    );
                    return Ok(exec::exit_code_of(&status));
                }
                eprintln!(
                    "claudectl: ERROR: Claude could not resume session {id} (exit code {}). \
                     Starting a new session in this pane on the same token; open the old \
                     conversation with /resume {id}.",
                    exec::exit_code_of(&status)
                );
                launch_args = super::failover::fresh_args(args)
                    .context("building fresh-fallback arguments")?;
                super::renew::keep_live_model(&mut launch_args, resume_model.as_deref());
                session.set_renewal("renewing")?;
                continue;
            }
            return Ok(exec::exit_code_of(&status));
        };
        resumed = Some((session_id.clone(), cause, revisions, auth_recovery));
        resume_model = super::renew::live_model(session.directory(), &session_id);
        if let Some(terminal) = &terminal {
            terminal.restore();
        }
        // A failover notice from this Claude, once the terminal is Claude's no longer.
        if let Some(notice) = &outcome.notice {
            eprintln!("claudectl: {notice}");
        }
        let mut continuation = auth_recovery.then(|| {
            continuation_decision(&outcome.activity, continuation_cap, session.directory())
        });
        // Renewing until the next Claude runs.
        session.set_renewal("renewing")?;
        let continue_request = match kind {
            RestartKind::Renew(access) => {
                let requested = continuation.is_some_and(ContinuationDecision::sent);
                launch_args = if auth_recovery && requested {
                    match super::failover::required_prompted_resume(
                        args,
                        &session_id,
                        super::failover::RECOVERY_PROMPT.to_owned(),
                    ) {
                        Ok(args) => args,
                        Err(error) => {
                            continuation = Some(ContinuationDecision::Skipped("resume_args_error"));
                            eprintln!("claudectl: authentication continuation skipped: {error:#}");
                            super::failover::unprompted_resume(args, &session_id)?
                        }
                    }
                } else if auth_recovery {
                    super::failover::unprompted_resume(args, &session_id)?
                } else {
                    super::failover::prompted_resume(args, &session_id, super::renew::CRON_NOTE)
                        .context("building renewal arguments")?
                };
                if let Some(signal) = session.renew_after_stop(
                    access,
                    cause == super::restart_gate::Cause::AuthRecovery,
                    |id| client.observe(id),
                    relaunch
                        .as_mut()
                        .expect("owned restart has a recovery attempt"),
                )? {
                    return Ok(128 + signal);
                }
                restarts.push(now());
                eprintln!("claudectl: server token renewed; resuming session {session_id}");
                requested
            }
            RestartKind::Failover {
                account,
                access,
                why,
                interrupted,
            } => {
                // A new session for the new account: its session.json names the new alias
                // before Claude starts again. The checked snapshot moves with it.
                // The switch was recorded when the account was reserved (`failover::reserve`).
                let requested = if auth_recovery {
                    continuation.is_some_and(ContinuationDecision::sent)
                } else {
                    interrupted
                };
                launch_args = if auth_recovery && requested {
                    match super::failover::required_prompted_resume(
                        args,
                        &session_id,
                        super::failover::RECOVERY_PROMPT.to_owned(),
                    ) {
                        Ok(args) => Ok(args),
                        Err(error) => {
                            continuation = Some(ContinuationDecision::Skipped("resume_args_error"));
                            eprintln!("claudectl: authentication continuation skipped: {error:#}");
                            super::failover::unprompted_resume(args, &session_id)
                        }
                    }
                } else if auth_recovery {
                    super::failover::unprompted_resume(args, &session_id)
                } else if interrupted {
                    super::failover::resume_args(args, &session_id)
                } else {
                    super::failover::prompted_resume(args, &session_id, super::renew::CRON_NOTE)
                }
                .context("building failover arguments")?;
                let from = session.account().alias.clone();
                let next = Session::new(paths, &account, access)?;
                snapshot.move_to(next.directory())?;
                hooks = Some(next.adopt_hook(&session)?);
                settings = user_settings.write(next.directory(), hooks.as_deref())?;
                session = next;
                tried.push(from.clone());
                failovers.push(now());
                eprintln!(
                    "claudectl: {from} {why}; resuming session {session_id} on {}",
                    account.alias
                );
                requested
            }
        };
        // Failover moves the hooks and settings into a new run directory. Arm cron
        // verification there, after either restart has selected its final session.
        let mut cron_armed = false;
        cron_recovery =
            match super::crons::Recovery::prepare(&paths.home, session.directory(), &session_id) {
                Ok(recovery) => {
                    cron_armed = recovery.is_some();
                    recovery
                }
                Err(error) => {
                    if let Err(error) = super::crons::log_notice(
                        &paths.home,
                        session.directory(),
                        &format!("cron recovery skipped: {error:#}"),
                    ) {
                        // The old child is stopped and the next has not spawned.
                        eprintln!("claudectl: could not record cron recovery: {error:#}");
                    }
                    None
                }
            };
        if let Some(mut recovery) = cron_recovery.take() {
            if continue_request {
                recovery.continue_request();
            }
            match recovery.resume_args(args, &session_id) {
                Ok(resumed_args) => {
                    launch_args = resumed_args;
                    cron_recovery = Some(recovery);
                    if auth_recovery && continue_request {
                        continuation = Some(ContinuationDecision::Sent("cron_recovery_combined"));
                    }
                }
                Err(error) => {
                    let message = match recovery.disarm(session.directory()) {
                        Ok(()) => format!("cron recovery skipped: {error:#}"),
                        Err(cleanup) => format!(
                            "cron recovery skipped: {error:#}; could not disarm: {cleanup:#}"
                        ),
                    };
                    if let Err(error) =
                        super::crons::log_notice(&paths.home, session.directory(), &message)
                    {
                        eprintln!("claudectl: could not record cron recovery: {error:#}");
                    }
                    cron_armed = false;
                    if auth_recovery && continue_request {
                        continuation = Some(ContinuationDecision::Sent("interrupted_turn"));
                    }
                }
            }
        }
        if auth_recovery {
            let decision = continuation.unwrap_or(ContinuationDecision::Skipped("unknown_state"));
            let successful_stop = outcome.activity.successful_stops > 0;
            super::restart_gate::continuation_record(
                &paths.home,
                session.directory(),
                super::restart_gate::ContinuationRecord {
                    session: Some(&session_id),
                    cause,
                    auth_recovery,
                    auth_failed_at: outcome.activity.idle.auth_failed,
                    cron_recovery: cron_armed && cron_recovery.is_some(),
                    sent: decision.sent(),
                    reason: decision.reason(),
                },
            );
            auth_recovery_cap = next_auth_recovery_cap(continuation_cap, decision, successful_stop);
        } else if outcome.activity.successful_stops > 0 {
            auth_recovery_cap = false;
        }
        super::renew::keep_live_model(&mut launch_args, resume_model.as_deref());
        first = false;
    }
}
#[cfg(not(unix))]
pub fn run(_: &Paths, _: &Client, _: &str, _: &Path, _: &[OsString], _: bool) -> Result<i32> {
    bail!("server sessions require Linux or macOS")
}

#[cfg(unix)]
struct Foreground(Option<libc::pid_t>);
#[cfg(unix)]
impl Foreground {
    fn with_sigttou_blocked(action: impl FnOnce() -> bool) -> bool {
        // SAFETY: change and restore this thread's signal mask around the terminal operation.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTTOU);
            if libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old) != 0 {
                return false;
            }
            let ok = action();
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
            ok
        }
    }
    fn set(group: libc::pid_t) -> bool {
        // SAFETY: tcsetpgrp assigns the terminal foreground to the already selected group.
        Self::with_sigttou_blocked(|| unsafe { libc::tcsetpgrp(libc::STDIN_FILENO, group) == 0 })
    }
    fn take(pid: u32) -> Self {
        let old = unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) };
        if old > 0 && Self::set(pid as i32) {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGCONT);
            };
            Self(Some(old))
        } else {
            Self(None)
        }
    }
}
#[cfg(unix)]
impl Drop for Foreground {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            Self::set(group);
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn continuation_decision_requires_an_unresolved_interrupted_turn() {
        let directory = tempfile::tempdir().unwrap();
        let mut interrupted = Activity::default();
        super::super::renew::fold(
            &mut interrupted.idle,
            &super::super::renew::parse_events(
                &[
                    r#"{"at":1,"event":"SessionStart","session_id":"s"}"#,
                    r#"{"at":2,"event":"UserPromptSubmit","session_id":"s"}"#,
                    r#"{"at":3,"event":"StopFailure","session_id":"s","error":"authentication_failed"}"#,
                ]
                .join("\n"),
            ),
        );
        assert!(continuation_decision(&interrupted, false, directory.path(),).sent());
        assert_eq!(
            continuation_decision(&interrupted, true, directory.path(),).reason(),
            "repeat_auth_failure_cap"
        );
        std::fs::write(
            directory.path().join("restart-status.json"),
            br#"{"attention_required":true}"#,
        )
        .unwrap();
        assert_eq!(
            continuation_decision(&interrupted, false, directory.path()).reason(),
            "attention_required"
        );
        std::fs::remove_file(directory.path().join("restart-status.json")).unwrap();

        let mut idle = Activity::default();
        super::super::renew::fold(
            &mut idle.idle,
            &super::super::renew::parse_events(
                &[
                    r#"{"at":1,"event":"SessionStart","session_id":"s"}"#,
                    r#"{"at":2,"event":"Stop","session_id":"s"}"#,
                    r#"{"at":3,"event":"StopFailure","session_id":"s","error":"authentication_failed"}"#,
                ]
                .join("\n"),
            ),
        );
        assert_eq!(idle.idle.auth_failed_interrupted, Some(false));
        assert_eq!(
            continuation_decision(&idle, false, directory.path(),).reason(),
            "not_interrupted"
        );

        let mut terminal = interrupted;
        terminal.terminal_input_at = Some(4);
        assert_eq!(
            continuation_decision(&terminal, false, directory.path(),).reason(),
            "new_terminal_input"
        );
        terminal.terminal_input_at = None;
        terminal.terminal_input_unknown = true;
        assert_eq!(
            continuation_decision(&terminal, false, directory.path(),).reason(),
            "unknown_state"
        );
        terminal.idle.incomplete_history = true;
        assert_eq!(
            continuation_decision(&terminal, false, directory.path(),).reason(),
            "unknown_state"
        );

        let mut mixed_failures = Activity::default();
        super::super::renew::fold(
            &mut mixed_failures.idle,
            &super::super::renew::parse_events(
                &[
                    r#"{"at":1,"event":"SessionStart","session_id":"s"}"#,
                    r#"{"at":2,"event":"UserPromptSubmit","session_id":"s"}"#,
                    r#"{"at":3,"event":"StopFailure","session_id":"s","error":"authentication_failed"}"#,
                    r#"{"at":4,"event":"StopFailure","session_id":"s","error":"other"}"#,
                ]
                .join("\n"),
            ),
        );
        let mixed_decision = continuation_decision(&mixed_failures, false, directory.path());
        assert_eq!(mixed_decision.reason(), "not_interrupted");
        assert!(next_auth_recovery_cap(true, mixed_decision, false));
        assert!(!next_auth_recovery_cap(true, mixed_decision, true));
    }

    #[test]
    fn the_hook_settings_record_failed_turns() {
        let home = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::from_home(home.path().into());
        let dir = paths.claudectl_dir().join("server/sessions/run-test");
        std::fs::create_dir_all(&dir).unwrap();
        let settings: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                super::write_hook_settings(&dir, std::path::Path::new("/bin/true")).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        for event in [
            "SessionStart",
            "UserPromptSubmit",
            "Stop",
            "StopFailure",
            "Notification",
            "SessionEnd",
        ] {
            assert!(settings["hooks"][event].is_array(), "{event}: {settings}");
        }
    }

    use super::*;

    #[cfg(unix)]
    #[test]
    fn program_refuses_explicit_and_path_only_shims() {
        use std::os::unix::fs::PermissionsExt;

        const CHILD: &str = "CLAUDECTL_TEST_SHIM_PATH";
        if let Some(shim) = std::env::var_os(CHILD) {
            let shim = Path::new(&shim);
            for path in [Path::new("claude"), shim] {
                assert_eq!(
                    program(path).unwrap_err().to_string(),
                    format!(
                        "{} is a claudectl shim, not Claude; pass the real Claude with --claude (see `claudectl shim status`)",
                        shim.display()
                    )
                );
            }
            return;
        }

        // Isolate PATH from other tests in this process.
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().canonicalize().unwrap().join("claude");
        std::fs::write(&shim, format!("#!/bin/sh\n{}\n", shim::MARKER)).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "central::session::tests::program_refuses_explicit_and_path_only_shims",
                "--nocapture",
            ])
            .env("PATH", dir.path())
            .env(CHILD, &shim)
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_shutdown_session_switch_retargets_only_same_account_recovery() {
        use super::super::restart_gate::Cause;
        let account = Account {
            provider: "anthropic".into(),
            account_id: "b".repeat(64),
            alias: "spare".into(),
            identity: Identity {
                account_uuid: "synthetic-account".into(),
                organization_uuid: "synthetic-org".into(),
            },
            available: true,
        };
        let access = Access {
            provider: account.provider.clone(),
            account_id: account.account_id.clone(),
            user_id: "synthetic-user".into(),
            identity: account.identity.clone(),
            access_token: "synthetic-token".into(),
            expires_at: i64::MAX,
            scopes: vec![],
            revision: "synthetic-revision".into(),
            generation: 1,
        };
        for (kind, cause, expected) in [
            (
                RestartKind::Renew(access.clone()),
                Cause::Renewal,
                "new-live",
            ),
            (
                RestartKind::Renew(access.clone()),
                Cause::AuthRecovery,
                "new-live",
            ),
            (
                RestartKind::Failover {
                    account,
                    access,
                    why: super::super::failover::USAGE_LIMIT,
                    interrupted: true,
                },
                Cause::Failover,
                "limited",
            ),
        ] {
            let restart = Restart {
                kind,
                session_id: "limited".into(),
                cause,
                revisions: Default::default(),
                continuation_cap: false,
                auth_recovery: false,
            }
            .with_current_session(Some("new-live"))
            .unwrap();
            assert_eq!(restart.session_id, expected, "{cause:?}");
        }
    }

    #[cfg(unix)]
    struct WaitingChild(std::process::Child);
    #[cfg(unix)]
    impl Drop for WaitingChild {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }

    #[cfg(unix)]
    fn admission_fixture() -> (tempfile::TempDir, WaitingChild, Monitor, Activity) {
        use std::os::unix::process::CommandExt;
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().into());
        let directory = root(&paths).join("sessions/run-admission");
        private_dir(&directory).unwrap();
        let child = WaitingChild(
            std::process::Command::new("/bin/sh")
                .args(["-c", "read -r _"])
                .stdin(std::process::Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let status = json!({"renewal":"on","alias":"work","pid":child.0.id()});
        atomic(&directory.join("session.json"), &status).unwrap();
        let at = now() - 600_000;
        std::fs::write(
            directory.join("events"),
            format!(
                "{}\n{}\n",
                json!({"at":at,"event":"SessionStart","session_id":"s"}),
                json!({"at":at,"event":"Stop","session_id":"s"}),
            ),
        )
        .unwrap();
        let mut activity = Activity::default();
        read_new_events(&directory.join("events"), &mut activity).unwrap();
        let monitor = Monitor {
            client: Client {
                connection: super::super::Connection {
                    server: "http://127.0.0.1:1".into(),
                    user_id: "offline".into(),
                    token_file: None,
                },
                token: "synthetic".into(),
                http: reqwest::blocking::Client::builder()
                    .no_proxy()
                    .build()
                    .unwrap(),
            },
            paths,
            directory,
            pid: child.0.id(),
            account: Account {
                provider: "anthropic".into(),
                account_id: "a".repeat(64),
                alias: "work".into(),
                identity: Identity {
                    account_uuid: "synthetic".into(),
                    organization_uuid: "synthetic".into(),
                },
                available: true,
            },
            held_revision: "old".into(),
            held_expires_at: now() + 240_000,
            renewable: true,
            recovery_resume: false,
            recovery_failure_reported: false,
            restarts: 1,
            tty: None,
            status,
            failover: Some(Failover {
                tried: vec![],
                moved_at: vec![now()],
            }),
            crons: None,
        };
        (home, child, monitor, activity)
    }

    #[cfg(unix)]
    fn admission_hold(home: &Path, pid: u32) -> PathBuf {
        let owner = Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "lstart="])
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .output()
            .unwrap();
        assert!(owner.status.success());
        let started = String::from_utf8(owner.stdout).unwrap();
        let path = home.join(".claudectl/server/holds/run-admission.json");
        private_dir(path.parent().unwrap()).unwrap();
        atomic(
            &path,
            &json!({"run":"run-admission","reason":"synthetic hold",
            "owner_pid":pid,"owner_started":started.trim(),"at":now(),"alias":"work"}),
        )
        .unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn completed_cron_recovery_logs_once_per_session() {
        const CHILD: &str = "CLAUDECTL_TEST_CRON_REPORT_ONCE";
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "central::session::tests::completed_cron_recovery_logs_once_per_session",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("HERDR_TAB_ID", "w9C:tF")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let (_home, _child, mut monitor, _activity) = admission_fixture();
        let fleet = monitor.paths.home.join("Code/.fleet/example");
        private_dir(&fleet).unwrap();
        std::fs::write(fleet.join("check.txt"), "Check the owned lanes.\n").unwrap();
        std::fs::write(
            fleet.join("operator.md"),
            "operator_tab: w9C:tF\ncron_prompts: check.txt */5 * * * *\n",
        )
        .unwrap();
        let recovery =
            super::super::crons::Recovery::prepare(&monitor.paths.home, &monitor.directory, "s")
                .unwrap()
                .unwrap();
        let transcript = monitor.paths.home.join("recovery.jsonl");
        let rows = [
            json!({"type":"user","sessionId":"s","message":{"content":recovery.prompt()}}),
            json!({"type":"assistant","sessionId":"s","uuid":"a","message":{"content":[{"type":"tool_use","name":"CronList","id":"list","input":{}}]}}),
            json!({"type":"user","sessionId":"s","sourceToolAssistantUUID":"a","message":{"content":[{"type":"tool_result","tool_use_id":"list","content":"inventory"}]},"toolUseResult":{"jobs":[{"id":"kept","cron":"*/5 * * * *","prompt":"Check the owned lanes.\n","recurring":true,"durable":false}]}}),
        ];
        std::fs::write(
            &transcript,
            rows.iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )
        .unwrap();
        monitor.crons = Some(recovery);
        let log = monitor
            .paths
            .home
            .join(".claudectl/server/cron-recovery.jsonl");
        monitor.check_crons(false).unwrap();
        assert!(!log.exists(), "no report before the recovery turn stops");
        super::super::crons::record_transcript(
            &monitor.directory,
            &json!({"hook_event_name":"Stop","session_id":"s","transcript_path":transcript}),
        )
        .unwrap();

        monitor.check_crons(false).unwrap();
        monitor.check_crons(true).unwrap();
        let text = std::fs::read_to_string(log).unwrap();
        let rows: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["session"], "run-admission");
        assert_eq!(rows[0]["message"], "crons intact: 1 jobs");
    }

    #[cfg(unix)]
    #[test]
    fn fresh_child_after_auth_recovery_does_not_redefer_renewal() {
        use super::super::restart_gate::{Cause, Gate};
        for startup in ["locked", "immediate", "delayed"] {
            let (_home, mut child, mut monitor, mut activity) = admission_fixture();
            let home = monitor.paths.home.clone();
            let directory = monitor.directory.clone();
            let failed_at = 1_797_990_167_382;
            let old_expiry = 1_797_989_940_389;
            let mut prior = Gate::new(&home, &directory, monitor.pid, "work");
            activity.idle.auth_failed = Some(failed_at);
            activity.idle.since = Some(failed_at);
            prior.revisions("old", None, Some("fresh"), old_expiry, Some(failed_at));
            assert!(prior.check(&activity.idle, Cause::AuthRecovery, old_expiry));
            prior.signalled(Cause::AuthRecovery, Some("s"));
            // Continuation was skipped (unknown_state), so recovery_resume stays false.
            assert!(!monitor.recovery_resume);
            let journal = home.join(".claudectl/server/restart-decisions.jsonl");
            let before = std::fs::read(&journal).unwrap();
            let status = directory.join("restart-status.json");
            let read = || serde_json::from_slice::<Value>(&private_read(&status).unwrap()).unwrap();
            let pending = read();
            assert_eq!(pending["reason"], "restart_pending");
            monitor.held_revision = "fresh".into();
            let expiry = now() + (1_798_018_743_324 - 1_797_990_174_062);
            monitor.held_expires_at = expiry;
            let events = directory.join("events");
            let lock = (startup == "locked")
                .then(|| super::super::restart_gate::admission(&directory).unwrap());
            let start = json!({"at":1_797_990_169_425_i64,"event":"SessionStart","session_id":"s"});
            let line = format!("{start}\n");
            std::fs::write(&events, if startup == "delayed" { "" } else { &line }).unwrap();
            let (stop, stopped) = std::sync::mpsc::channel();
            let watcher = std::thread::spawn(move || monitor.watch(stopped));
            let deadline = Instant::now() + Duration::from_secs(20);
            let wait_for = |key: &str, value: Value| {
                while read()[key] != value && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert_eq!(read()[key], value);
            };
            wait_for("expires_at", json!(expiry));
            if startup == "delayed" {
                assert_eq!(read()["deferred"], false);
                assert!(read()["activity"]["quiet_since"].is_null());
                std::fs::write(events, line).unwrap();
            }
            if lock.is_some() {
                assert_eq!(read()["reason"], "evidence_unknown");
            } else {
                wait_for("session_id", json!("s"));
                assert_eq!(std::fs::read(journal).unwrap(), before);
                assert_eq!(read()["deferred"], false);
                let total = "restart_deferred_total";
                assert_eq!(read()[total], pending[total]);
            }
            assert!(child.0.try_wait().unwrap().is_none());
            stop.send(()).unwrap();
            drop(lock);
            assert!(watcher.join().unwrap().restart.is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn option_b_final_signal_requires_a_completed_quiet_window() {
        let (_home, mut child, monitor, mut activity) = admission_fixture();
        activity.idle.since = Some(now() - 600_001);
        let mut gate = super::super::restart_gate::Gate::new(
            &monitor.paths.home,
            &monitor.directory,
            monitor.pid,
            &monitor.account.alias,
        );
        let cause = super::super::restart_gate::Cause::Renewal;
        assert!(!gate.check_at(
            &activity.idle,
            cause,
            i64::MAX,
            Instant::now() - Duration::from_secs(600)
        ));
        assert_eq!(
            monitor.stop_for_restart(
                &mut activity,
                &mut gate,
                &super::super::renew::timing(),
                cause
            ),
            Ok(Some("s".into()))
        );
        let status: Value =
            serde_json::from_slice(&private_read(&monitor.directory.join("session.json")).unwrap())
                .unwrap();
        assert_eq!(status["renewal"], "renewing");
        assert!(!child.0.wait().unwrap().success());
    }

    #[cfg(unix)]
    #[test]
    fn captured_new_revision_does_not_restart_a_healthy_monitor() {
        let captured: Value =
            serde_json::from_str(include_str!("../tests/fixtures/restart-cadence.json")).unwrap();
        let held_for = captured["healthy_held"]["expires_at"].as_i64().unwrap()
            - captured["healthy_held"]["forced_at"].as_i64().unwrap();
        let waited = captured["healthy_held"]["forced_at"].as_i64().unwrap()
            - captured["healthy_held"]["observed_at"].as_i64().unwrap();
        for busy in [true, false] {
            let (_home, mut child, mut monitor, mut activity) = admission_fixture();
            monitor.held_expires_at = now() + held_for;
            activity.idle.since = (!busy).then(|| now() - 600_001);
            let mut gate = super::super::restart_gate::Gate::new(
                &monitor.paths.home,
                &monitor.directory,
                monitor.pid,
                &monitor.account.alias,
            );
            let cause = super::super::restart_gate::Cause::Renewal;
            gate.request_at(
                cause,
                Instant::now() - Duration::from_millis(waited as u64),
                monitor.held_expires_at,
            );
            assert_eq!(
                monitor.stop_for_restart(
                    &mut activity,
                    &mut gate,
                    &super::super::renew::timing(),
                    cause,
                ),
                Err(()),
                "a replacement revision must not restart a healthy child; busy={busy}",
            );
            assert!(child.0.try_wait().unwrap().is_none());
            let status: Value = serde_json::from_slice(
                &private_read(&monitor.directory.join("session.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(status["renewal"], "on");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_healthy_candidate_never_arms_the_margin_deadline_or_hold_notice() {
        let (_home, mut child, mut monitor, mut activity) = admission_fixture();
        monitor.held_expires_at = now() + 28_800_000;
        activity.idle.since = None;
        let mut gate = super::super::restart_gate::Gate::new(
            &monitor.paths.home,
            &monitor.directory,
            monitor.pid,
            &monitor.account.alias,
        );
        let hold = admission_hold(&monitor.paths.home, monitor.pid);
        let start = Instant::now() - Duration::from_secs(601);
        let cause = super::super::restart_gate::Cause::Renewal;
        gate.request_at(cause, start, monitor.held_expires_at);
        assert!(!gate.check_at(
            &activity.idle,
            cause,
            monitor.held_expires_at,
            Instant::now()
        ));
        let journal = monitor
            .paths
            .home
            .join(".claudectl/server/restart-decisions.jsonl");
        let records = std::fs::read_to_string(journal).unwrap();
        assert!(
            !records.contains("restart_blocked_by_hold"),
            "a healthy candidate emitted a forced-restart hold notice"
        );
        std::fs::remove_file(hold).unwrap();

        // Entering the real expiry margin starts its own clock. The old observation
        // must not turn a busy child into an immediate forced restart.
        monitor.held_expires_at = now() + 240_000;
        gate.request_at(cause, Instant::now(), monitor.held_expires_at);
        assert_eq!(
            monitor.stop_for_restart(
                &mut activity,
                &mut gate,
                &super::super::renew::timing(),
                cause
            ),
            Err(())
        );
        assert!(child.0.try_wait().unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn real_expiry_margin_and_fresh_rejection_still_restart_the_monitor() {
        use super::super::restart_gate::Cause;
        for (expires_in, rejected, cause) in [
            (-1, false, Cause::Renewal),
            (240_000, false, Cause::Renewal),
            (28_000_000, true, Cause::AuthRecovery),
        ] {
            let (_home, mut child, mut monitor, mut activity) = admission_fixture();
            monitor.held_expires_at = now() + expires_in;
            activity.idle.since = None;
            if rejected {
                use std::io::Write;
                writeln!(std::fs::OpenOptions::new().append(true)
                    .open(monitor.directory.join("events")).unwrap(), "{}",
                    json!({"at":now(),"event":"StopFailure","session_id":"s","error":"authentication_failed"})).unwrap();
                monitor.read_events(&mut activity).unwrap();
            }
            let mut gate = super::super::restart_gate::Gate::new(
                &monitor.paths.home,
                &monitor.directory,
                monitor.pid,
                &monitor.account.alias,
            );
            {
                activity.idle.since = Some(now() - 600_001);
                assert_eq!(
                    gate.check_at(
                        &activity.idle,
                        cause,
                        monitor.held_expires_at,
                        Instant::now() - Duration::from_secs(601)
                    ),
                    rejected
                );
            }
            gate.request_at(cause, Instant::now(), monitor.held_expires_at);
            assert_eq!(
                monitor.stop_for_restart(
                    &mut activity,
                    &mut gate,
                    &super::super::renew::timing(),
                    cause
                ),
                Ok(Some("s".into()))
            );
            assert!(!child.0.wait().unwrap().success());
        }
    }

    #[cfg(unix)]
    #[test]
    fn successful_stop_cancels_auth_recovery_before_the_final_signal() {
        use std::io::Write;
        let (_home, mut child, mut monitor, mut activity) = admission_fixture();
        monitor.held_expires_at = now() + 28_000_000;
        let events = monitor.directory.join("events");
        writeln!(std::fs::OpenOptions::new().append(true).open(&events).unwrap(), "{}",
            json!({"at":now(),"event":"StopFailure","session_id":"s","error":"authentication_failed"})).unwrap();
        monitor.read_events(&mut activity).unwrap();
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(&events)
                .unwrap(),
            "{}",
            json!({"at":now(),"event":"Stop","session_id":"s"})
        )
        .unwrap();
        let mut gate = super::super::restart_gate::Gate::new(
            &monitor.paths.home,
            &monitor.directory,
            monitor.pid,
            &monitor.account.alias,
        );
        assert_eq!(
            monitor.stop_for_restart(
                &mut activity,
                &mut gate,
                &super::super::renew::timing(),
                super::super::restart_gate::Cause::AuthRecovery
            ),
            Err(())
        );
        assert!(child.0.try_wait().unwrap().is_none());
        let status: Value =
            serde_json::from_slice(&private_read(&monitor.directory.join("session.json")).unwrap())
                .unwrap();
        assert_eq!(status["renewal"], "on");
    }

    #[cfg(unix)]
    #[test]
    fn stop_between_fork_and_registration_never_executes_the_replacement() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::CommandExt;
        const CHILD: &str = "CLAUDECTL_TEST_RELAUNCH_FORK";
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "central::session::tests::stop_between_fork_and_registration_never_executes_the_replacement", "--nocapture"])
                .env(CHILD, "1").output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let (_home, session) = session_fixture();
        let snapshot = session.directory().join("claude");
        let launched = session.directory().join("replacement-started");
        std::fs::write(&snapshot, "#!/bin/sh\nprintf started > \"$1\"\n").unwrap();
        std::fs::set_permissions(&snapshot, std::fs::Permissions::from_mode(0o700)).unwrap();
        // This fixture ignores forwarded TERM. Receiving a launch permit would exec the
        // replacement and leave its marker, even under that adverse disposition.
        let hook = session.directory().join("claudectl-hook");
        std::fs::write(
            &hook,
            r#"#!/usr/bin/env python3
import os, sys
if os.read(int(sys.argv[3]), 1) == b"G":
    target = os.path.join(os.environ["CLAUDECTL_SERVER_RUN"], "claude")
    os.execv(target, [target, *sys.argv[5:]])
"#,
        )
        .unwrap();
        std::fs::set_permissions(hook, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (mut command, gate) = super::super::resume_launch::prepare(&session, false).unwrap();
        command.arg(&launched).process_group(0);
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        exec::signals::install();
        let parent = std::process::id() as i32;
        // SAFETY: the forked fixture uses only signal, kill and read before exec.
        unsafe {
            command.pre_exec(move || {
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
                if libc::kill(parent, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut ack = 0u8;
                if libc::read(receiver.as_raw_fd(), (&mut ack as *mut u8).cast(), 1) != 1 {
                    return Err(std::io::Error::other("wrapper did not observe the signal"));
                }
                Ok(())
            });
        }
        let ready = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while exec::signals::stop_request().is_none() && Instant::now() < deadline {
                std::thread::yield_now();
            }
            assert_eq!(exec::signals::stop_request(), Some(libc::SIGTERM));
            sender.write_all(b"x").unwrap();
        });
        let mut child = command.spawn().unwrap();
        drop(command);
        let _launch = super::super::resume_launch::register(child.id(), gate);
        ready.join().unwrap();
        exec::wait_exit_no_reap(child.id(), false).unwrap();
        exec::signals::unwatch();
        child.wait().unwrap();
        exec::signals::reset();
        assert!(
            !launched.exists(),
            "replacement ran after the wrapper received SIGTERM"
        );
    }

    #[cfg(unix)]
    #[test]
    fn wrapper_term_stops_a_leader_which_ignores_the_forwarded_signal() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        const ISOLATED: &str = "CLAUDECTL_TEST_WRAPPER_TERM_GRACE";
        if std::env::var_os(ISOLATED).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "central::session::tests::wrapper_term_stops_a_leader_which_ignores_the_forwarded_signal", "--nocapture"])
                .env(ISOLATED, "1")
                .env("CLAUDECTL_TEST_RENEW_FAST", "1")
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let (_home, original, mut monitor, mut activity) = admission_fixture();
        drop(original);
        let mut child = WaitingChild(
            Command::new("/bin/sh")
                .args(["-c", "trap '' TERM; echo ready; exec /bin/cat"])
                .process_group(0)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut ready = String::new();
        BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        monitor.pid = child.0.id();
        exec::signals::install();
        exec::signals::watch(monitor.pid);
        activity.idle.auth_failed = Some(now());
        let cause = super::super::restart_gate::Cause::AuthRecovery;
        let mut gate = super::super::restart_gate::Gate::new(
            &monitor.paths.home,
            &monitor.directory,
            monitor.pid,
            &monitor.account.alias,
        );
        assert!(gate.check(&activity.idle, cause, monitor.held_expires_at));
        let start = Instant::now();
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        assert!(
            monitor
                .stop_for_restart(
                    &mut activity,
                    &mut gate,
                    &super::super::renew::timing(),
                    cause
                )
                .is_err(),
            "a live cancelled child still needs the monitor's save grace"
        );
        let (stop, stopped) = std::sync::mpsc::channel();
        let watcher = std::thread::spawn(move || monitor.watch(stopped));
        while !exec::has_exited(child.0.id())
            && start.elapsed() < exec::STOP_GRACE + Duration::from_secs(3)
        {
            std::thread::sleep(Duration::from_millis(25));
        }
        let stopped_in_time = exec::has_exited(child.0.id());
        stop.send(()).unwrap();
        assert!(watcher.join().unwrap().restart.is_none());
        exec::signals::unwatch();
        exec::signals::reset();
        assert!(start.elapsed() >= exec::STOP_GRACE);
        assert!(
            stopped_in_time,
            "wrapper termination never escalated after the save grace"
        );
    }

    #[cfg(unix)]
    #[test]
    fn captured_auth_failure_revalidates_cached_candidate_in_monitor() {
        const CHILD: &str = "CLAUDECTL_TEST_CADENCE_CANDIDATE";
        if std::env::var_os(CHILD).is_none() {
            for scenario in [
                "current",
                "observe-fails",
                "acquire-fails",
                "expiry-observe-fails",
                "held-current",
                "wrapper-term",
                "hook-user-exit",
                "hook-shutdown",
                "hook-unknown",
                "late-hook-exit",
            ] {
                let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "central::session::tests::captured_auth_failure_revalidates_cached_candidate_in_monitor",
                    "--nocapture",
                ])
                .env(CHILD, scenario)
                .env("CLAUDECTL_TEST_RENEW_FAST", "1")
                .env("CLAUDECTL_RESTART_MAX_WAIT_SECS", if matches!(scenario, "current" | "held-current" | "hook-user-exit" | "hook-shutdown" | "hook-unknown") { "0" } else { "1" })
                .env("CLAUDECTL_ALLOW_INSECURE_LOOPBACK", "1")
                .output()
                .unwrap();
                assert!(
                    output.status.success(),
                    "{} {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        }
        let scenario = std::env::var(CHILD).unwrap();
        let observation_failure = match scenario.as_str() {
            "observe-fails" => Some(("unavailable", "observe", "B")),
            "acquire-fails" => Some(("old", "acquire", "old")),
            "expiry-observe-fails" => Some(("unavailable", "observe", "B")),
            _ => None,
        };

        use std::io::{BufRead, Read, Write};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };
        let (_home, mut child, mut monitor, _activity) = admission_fixture();
        let captured: Value =
            serde_json::from_str(include_str!("../tests/fixtures/restart-cadence.json")).unwrap();
        monitor.held_expires_at = now()
            + captured["fresh_auth"]["held_expires_at"].as_i64().unwrap()
            - captured["fresh_auth"]["at"].as_i64().unwrap();
        if scenario == "expiry-observe-fails" {
            monitor.held_expires_at = now() + 1_000;
        }
        let wrapper_stop = scenario == "wrapper-term";
        if wrapper_stop {
            exec::signals::install();
            exec::signals::watch(child.0.id());
        }
        let events = monitor.directory.join("events");
        std::fs::write(
            &events,
            format!(
                "{}\n{}\n",
                json!({"at":now(),"event":"SessionStart","session_id":"s"}),
                json!({"at":now(),"event":"UserPromptSubmit","session_id":"s"}),
            ),
        )
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let current = Arc::new(Mutex::new("B"));
        let finished = Arc::new(AtomicBool::new(false));
        let server_current = current.clone();
        let server_finished = finished.clone();
        let server_events = events.clone();
        let hold_path = monitor
            .paths
            .home
            .join(".claudectl/server/holds/run-admission.json");
        let server_home = monitor.paths.home.clone();
        let held_pid = monitor.pid;
        let delayed_signal = scenario == "held-current";
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut first = true;
            let mut held_once = false;
            while !server_finished.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(stream) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("synthetic server: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(&mut stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                drop(reader);
                let (status, body) = if request.starts_with("POST /v2/anthropic/token ") {
                    let input: Value = serde_json::from_slice(&body).unwrap();
                    let current = *server_current.lock().unwrap();
                    if delayed_signal && current == "C" && !held_once {
                        admission_hold(&server_home, held_pid);
                        held_once = true;
                    }
                    let revision = if input["previous_revision"].is_string() {
                        if current == "old" {
                            "unavailable"
                        } else {
                            "unnecessary-forced-refresh"
                        }
                    } else {
                        current
                    };
                    if first {
                        first = false;
                        writeln!(
                            std::fs::OpenOptions::new()
                                .append(true)
                                .open(&server_events)
                                .unwrap(),
                            "{}",
                            json!({"at":now(),"event":"Stop","session_id":"s"})
                        )
                        .unwrap();
                    }
                    if revision == "unavailable" {
                        ("503 Unavailable", "{}".into())
                    } else {
                        ("200 OK", json!({"provider":"anthropic","account_id":"a".repeat(64),
                        "user_id":"offline","identity":{"account_uuid":"synthetic","organization_uuid":"synthetic"},
                        "access_token":"synthetic-only","expires_at":now()+28_800_000,
                        "scopes":["user:inference"],"revision":revision,"generation":2}).to_string())
                    }
                } else {
                    ("503 Unavailable", "{}".into())
                };
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        monitor.client.connection.server = origin;
        let directory = monitor.directory.clone();
        let (stop, stopped) = std::sync::mpsc::channel();
        let watcher = std::thread::spawn(move || monitor.watch(stopped));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let status = private_read(&directory.join("restart-status.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            if status.is_some_and(|status| status["reason"] == "quiet_window") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Monitor never cached the first successor"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        *current.lock().unwrap() = observation_failure.map_or("C", |failure| failure.0);
        if scenario != "expiry-observe-fails" {
            writeln!(std::fs::OpenOptions::new().append(true).open(&events).unwrap(),
            "{}", json!({"at":now(),"event":"StopFailure","session_id":"s","error":"authentication_failed"})).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        if delayed_signal {
            let journal = directory
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("restart-decisions.jsonl");
            for later_tick in [false, true] {
                loop {
                    let observed = std::fs::read_to_string(&journal).unwrap_or_default();
                    if observed.lines().any(|line| {
                        serde_json::from_str::<Value>(line).is_ok_and(|row| {
                            row["current_revision"] == "C"
                                && if later_tick {
                                    row["event"] == "restart_deferred"
                                        && row["session_id"] == "s-delayed"
                                } else {
                                    row["event"] == "restart_blocked_by_hold"
                                }
                        })
                    }) {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "held recovery did not reach its next tick"
                    );
                    assert!(child.0.try_wait().unwrap().is_none());
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !later_tick {
                    writeln!(
                        std::fs::OpenOptions::new()
                            .append(true)
                            .open(&events)
                            .unwrap(),
                        "{}",
                        json!({"at":now(),"event":"StopFailure","session_id":"s-delayed","error":"authentication_failed"})
                    )
                    .unwrap();
                }
            }
            std::fs::remove_file(hold_path).unwrap();
        }
        if let Some((_, failed_stage, expected_current)) = observation_failure {
            let journal = directory
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("restart-decisions.jsonl");
            loop {
                let observed = std::fs::read_to_string(&journal).unwrap_or_default();
                if observed
                    .lines()
                    .filter(|line| {
                        serde_json::from_str::<Value>(line).is_ok_and(|record| {
                            record["event"] == "recovery_failed" && record["reason"] == failed_stage
                        })
                    })
                    .count()
                    >= 2
                {
                    break;
                }
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "failed observation reused cached B on a later tick"
                );
                assert!(
                    Instant::now() < deadline,
                    "failed observation was not reported"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "failed check used cached B"
            );
            let failure: Value = std::fs::read_to_string(&journal)
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|record| {
                    record["event"] == "recovery_failed" && record["reason"] == failed_stage
                })
                .unwrap();
            assert_eq!(failure["held_revision"], "old");
            assert_eq!(failure["cached_revision"], "B");
            assert_eq!(failure["current_revision"], expected_current);
            let status: Value =
                serde_json::from_slice(&private_read(&directory.join("session.json")).unwrap())
                    .unwrap();
            assert_eq!(status["renewal"], "on");
            stop.send(()).unwrap();
            assert!(watcher.join().unwrap().restart.is_none());
            finished.store(true, Ordering::SeqCst);
            server.join().unwrap();
            return;
        }
        while !exec::has_exited(child.0.id()) {
            assert!(
                Instant::now() < deadline,
                "Monitor did not recover a rejected token"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let hook_exit = match scenario.as_str() {
            "hook-user-exit" => Some(("prompt_input_exit", now() + 5_000)),
            "hook-shutdown" => Some(("other", 1)),
            "hook-unknown" => Some(("unknown", now() + 5_000)),
            _ => None,
        };
        if let Some((reason, hook_clock)) = hook_exit {
            // The child's exit proves delivery. Its hook clock can lag, or an explicit
            // user exit can publish after signal delivery.
            super::super::renew::record_hook(
                directory.parent().unwrap(),
                &directory,
                &json!({"hook_event_name":"SessionEnd","session_id":"s","reason":reason})
                    .to_string(),
                hook_clock,
            )
            .unwrap();
        }
        if wrapper_stop {
            // A user stops the wrapper after its own TERM, before it drains the child.
            assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        }
        if scenario == "late-hook-exit" {
            // The native hook starts before the leader exits, then reads its reason
            // and finishes during group teardown.
            atomic(
                &directory.join(format!("session-end-intent.{}", std::process::id())),
                &json!({"at":now(),"session_id":null}),
            )
            .unwrap();
        }
        stop.send(()).unwrap();
        let mut outcome = watcher.join().unwrap();
        finished.store(true, Ordering::SeqCst);
        server.join().unwrap();
        if wrapper_stop {
            exec::signals::unwatch();
            exec::signals::reset();
            assert!(
                outcome.restart.is_none(),
                "wrapper SIGTERM must cancel an owned restart"
            );
            return;
        }
        if scenario == "late-hook-exit" {
            assert!(outcome.restart.is_some());
            let record = |event, session, reason| {
                super::super::renew::record_hook(
                    directory.parent().unwrap(),
                    &directory,
                    &json!({"hook_event_name":event,"session_id":session,"reason":reason})
                        .to_string(),
                    now(),
                )
                .unwrap();
            };
            record("SessionEnd", "s", "other");
            assert!(outcome.restart_after_teardown(&directory).unwrap());
            record("SessionStart", "next", "resume");
            record("SessionEnd", "s", "resume");
            assert!(outcome.restart_after_teardown(&directory).unwrap());
            assert_eq!(outcome.restart.as_ref().unwrap().session_id, "next");

            // A surviving hook can still be reading its native SessionEnd payload.
            let pending = directory.join("session-end-intent.1");
            atomic(&pending, &json!({"at":now(),"session_id":null})).unwrap();
            assert!(!outcome.restart_after_teardown(&directory).unwrap());
            std::fs::remove_file(pending).unwrap();

            let events = directory.join("events");
            let saved = directory.join("saved-events");
            std::fs::rename(&events, &saved).unwrap();
            assert!(
                outcome.restart_after_teardown(&directory).unwrap(),
                "an unavailable workload log must not strand a known session"
            );
            std::fs::rename(&saved, &events).unwrap();
            // The final log can disappear before we read either the conversation
            // switch or its explicit exit. The exit still belongs to this child.
            record("SessionStart", "last", "resume");
            record("SessionEnd", "last", "prompt_input_exit");
            let damaged = std::fs::read_to_string(&events)
                .unwrap()
                .lines()
                .map(|line| {
                    let row: Value = serde_json::from_str(line).unwrap();
                    if row["event"] == "SessionStart" && row["session_id"] == "last" {
                        "broken"
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(&events, format!("{damaged}\n")).unwrap();
            assert!(
                !outcome.restart_after_teardown(&directory).unwrap(),
                "a damaged switch cannot dismiss the new conversation's exit"
            );
            assert!(
                !outcome.restart_after_teardown(&directory).unwrap(),
                "a subsequent empty read cannot restore lost lifecycle evidence"
            );
            std::fs::remove_file(&events).unwrap();

            assert!(
                !outcome.restart_after_teardown(&directory).unwrap(),
                "exit arrived during descendant teardown"
            );
            return;
        }
        if let Some((reason, _)) = hook_exit {
            assert_eq!(
                outcome.restart_after_teardown(&directory).unwrap(),
                reason == "other",
                "SessionEnd {reason}"
            );
            return;
        }
        let RestartKind::Renew(access) = outcome.restart.unwrap().kind else {
            panic!("expected same-account recovery");
        };
        assert_eq!(
            access.revision, "C",
            "recovery reused the cached B revision"
        );
        let journal = std::fs::read_to_string(
            directory
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("restart-decisions.jsonl"),
        )
        .unwrap();
        let forced: Value = journal
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|record| record["event"] == "restart_forced")
            .unwrap();
        assert_eq!(forced["held_revision"], "old");
        assert_eq!(
            forced["cached_revision"],
            if delayed_signal { "C" } else { "B" }
        );
        assert_eq!(forced["current_revision"], "C");
        assert!(
            !journal.contains("synthetic-only"),
            "token bytes leaked into diagnostics"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_persistently_unavailable_signal_lock_counts_one_failure() {
        let (_home, mut child, monitor, mut activity) = admission_fixture();
        let mut gate = super::super::restart_gate::Gate::new(
            &monitor.paths.home,
            &monitor.directory,
            monitor.pid,
            &monitor.account.alias,
        );
        let cause = super::super::restart_gate::Cause::Renewal;
        gate.request_at(
            cause,
            Instant::now() - Duration::from_secs(600),
            monitor.held_expires_at,
        );
        let lock = monitor.directory.join("restart-signal.lock");
        std::fs::create_dir(&lock).unwrap();
        for _ in 0..3 {
            assert!(
                monitor
                    .stop_for_restart(
                        &mut activity,
                        &mut gate,
                        &super::super::renew::timing(),
                        cause
                    )
                    .is_err()
            );
        }
        assert!(child.0.try_wait().unwrap().is_none());
        let records =
            std::fs::read_to_string(root(&monitor.paths).join("restart-decisions.jsonl")).unwrap();
        assert_eq!(
            records
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|row| row["event"] == "recovery_failed"
                    && row["reason"] == "session_end_intent")
                .count(),
            1
        );
        std::fs::remove_dir(lock).unwrap();
        assert!(
            monitor
                .stop_for_restart(
                    &mut activity,
                    &mut gate,
                    &super::super::renew::timing(),
                    cause
                )
                .unwrap()
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn renewal_deadline_uses_the_final_live_id_without_waiting_for_locks() {
        let (_home, mut child, monitor, mut activity) = admission_fixture();
        let lock = super::super::restart_gate::admission(&monitor.directory).unwrap();
        let hook_lock = super::super::restart_gate::hook_admission(&monitor.directory).unwrap();
        activity.idle.since = None;
        let mut gate = super::super::restart_gate::Gate::new(
            &monitor.paths.home,
            &monitor.directory,
            monitor.pid,
            &monitor.account.alias,
        );
        let cause = super::super::restart_gate::Cause::Renewal;
        gate.request_at(
            cause,
            Instant::now() - Duration::from_secs(600),
            monitor.held_expires_at,
        );
        use std::io::Write;
        let live = "31555be4-b5c0-4323-ab8b-5afe6b2ca78e";
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(monitor.directory.join("events"))
                .unwrap(),
            "{}",
            json!({"at":now(),"event":"UserPromptSubmit","session_id":live})
        )
        .unwrap();
        assert_eq!(
            monitor.stop_for_restart(
                &mut activity,
                &mut gate,
                &super::super::renew::timing(),
                cause,
            ),
            Ok(Some(live.into()))
        );
        drop(hook_lock);
        drop(lock);
        assert!(!child.0.wait().unwrap().success());
        let journal = std::fs::read_to_string(
            monitor
                .paths
                .home
                .join(".claudectl/server/restart-decisions.jsonl"),
        )
        .unwrap();
        let forced: Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
        assert_eq!(forced["reason"], "renewal_deadline");
        assert_eq!(forced["session_id"], live);
        assert_eq!(forced["metric"]["value"], 1);
    }

    #[cfg(unix)]
    #[test]
    fn final_admission_defers_without_waiting_for_hook_or_restart_locks() {
        for hook_lock in [true, false] {
            for cause in [
                super::super::restart_gate::Cause::Renewal,
                super::super::restart_gate::Cause::Failover,
            ] {
                let (_home, mut child, monitor, mut activity) = admission_fixture();
                let directory = monitor.directory.clone();
                let lock = if hook_lock {
                    super::super::restart_gate::hook_admission(&directory).unwrap()
                } else {
                    super::super::restart_gate::admission(&directory).unwrap()
                };
                let (sent, received) = std::sync::mpsc::channel();
                let worker = std::thread::spawn(move || {
                    let mut gate = super::super::restart_gate::Gate::new(
                        &monitor.paths.home,
                        &monitor.directory,
                        monitor.pid,
                        &monitor.account.alias,
                    );
                    let deferred = monitor
                        .stop_for_restart(
                            &mut activity,
                            &mut gate,
                            &super::super::renew::timing(),
                            cause,
                        )
                        .is_err();
                    sent.send(deferred).unwrap();
                });
                let result = received.recv_timeout(Duration::from_secs(1));
                drop(lock);
                worker.join().unwrap();
                assert!(
                    matches!(result, Ok(true)),
                    "final admission waited or signaled without proof"
                );
                assert!(child.0.try_wait().unwrap().is_none());
                let status: Value =
                    serde_json::from_slice(&private_read(&directory.join("session.json")).unwrap())
                        .unwrap();
                assert_eq!(status["renewal"], "on");
                let deferred: Value = serde_json::from_slice(
                    &private_read(&directory.join("restart-status.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(deferred["reason"], "quiet_window");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_usage_observation_keeps_the_confirmation_deadline() {
        let (_home, _child, monitor, mut activity) = admission_fixture();
        let failed_at = activity.idle.since.unwrap();
        activity.idle.limited = Some(("s".into(), failed_at));
        let mut gate = super::super::restart_gate::Gate::new(
            &monitor.paths.home,
            &monitor.directory,
            monitor.pid,
            &monitor.account.alias,
        );
        let observed = Instant::now() - Duration::from_secs(601);
        assert!(!gate.check_at(
            &activity.idle,
            super::super::restart_gate::Cause::Failover,
            monitor.held_expires_at,
            observed,
        ));
        assert!(gate.check(
            &activity.idle,
            super::super::restart_gate::Cause::Failover,
            monitor.held_expires_at,
        ));
        let mut pending = Pending::default();
        assert!(
            monitor
                .failover_target(
                    &mut activity,
                    &mut gate,
                    &super::super::renew::timing(),
                    &mut pending,
                    failed_at,
                    now,
                )
                .is_none()
        );
        assert!(pending.last_read > 0);
        assert!(
            pending.deadline.expired(
                failed_at,
                now() + super::super::failover::CONFIRM_FOR_MS + 1,
            ),
            "a failed usage read must not stop the six-minute confirmation clock"
        );
    }

    // Run with only the synthetic machine credentials and the loopback opt-in.
    #[cfg(all(unix, feature = "server"))]
    fn rerun_in_loopback_child(test: &str) -> bool {
        const CHILD: &str = "CLAUDECTL_TEST_MONITOR_LOOPBACK";
        if std::env::var(CHILD).as_deref() == Ok(test) {
            return false;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("central::session::tests::{test}"),
                "--nocapture",
            ])
            .env_clear()
            .env(CHILD, test)
            .env("CLAUDECTL_ALLOW_INSECURE_LOOPBACK", "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    #[cfg(all(unix, feature = "server"))]
    fn with_monitor_server<T>(
        monitor: &mut Monitor,
        reply: impl Fn(&str, &[u8]) -> Option<Value> + Send + Sync + 'static,
        run: impl FnOnce(&mut Monitor, &dyn Fn() -> Vec<String>) -> T,
    ) -> T {
        use axum::{
            Json, Router,
            body::Bytes,
            http::{Method, StatusCode, Uri},
        };
        use std::sync::{Arc, Mutex};

        let requests = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new().fallback({
            let reply = Arc::new(reply);
            let requests = requests.clone();
            move |method: Method, uri: Uri, bytes: Bytes| {
                let request = format!("{method} {uri}");
                let body = reply(&request, &bytes);
                requests.lock().unwrap().push(request);
                async move {
                    match body {
                        Some(body) => (StatusCode::OK, Json(body)),
                        None => (StatusCode::NOT_FOUND, Json(Value::Null)),
                    }
                }
            }
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let server_dir = root(&monitor.paths);
        let machine = server_dir.join("machine.json");
        atomic(&machine, &"synthetic").unwrap();
        atomic(
            &server_dir.join("connection.json"),
            &json!({
                "server": format!("http://{}", listener.local_addr().unwrap()),
                "user_id": "synthetic", "token_file": machine,
            }),
        )
        .unwrap();
        monitor.client = Client::load(&monitor.paths).unwrap();
        std::thread::scope(|scope| {
            let (_stop, stopped) = tokio::sync::oneshot::channel::<()>();
            scope.spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        axum::serve(tokio::net::TcpListener::from_std(listener).unwrap(), app)
                            .with_graceful_shutdown(async {
                                let _ = stopped.await;
                            })
                            .await
                            .unwrap();
                    });
            });
            run(monitor, &|| std::mem::take(&mut *requests.lock().unwrap()))
        })
    }

    #[cfg(all(unix, feature = "server"))]
    #[test]
    fn renewal_reobserves_once_when_quiet_opens_inside_the_poll_interval() {
        use super::super::{
            renew,
            restart_gate::{Cause, Gate},
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let test = "renewal_reobserves_once_when_quiet_opens_inside_the_poll_interval";
        if rerun_in_loopback_child(test) {
            return;
        }
        for (fallback, first, revision, extra_ms, should_restart) in [
            (true, "cached", "old", 0, false),
            (true, "cached", "fresh", 28_800_000, true),
            (false, "cached", "old", 0, false),
            (false, "cached", "fresh", 28_800_000, true),
            (false, "old", "old", 0, false),
            (false, "old", "short", -1, false),
            (false, "old", "wrong-scope", 28_800_000, false),
            (false, "old", "fresh", 28_800_000, true),
        ] {
            let case = format!("fallback={fallback}, {first} to {revision}");
            let (_home, child, mut monitor, mut activity) = admission_fixture();
            if fallback {
                let path = monitor.directory.join("events");
                let log = std::fs::read_to_string(&path).unwrap();
                let limit = json!({"at":activity.idle.since,"event":"StopFailure",
                    "session_id":"s","error":"rate_limit"});
                std::fs::write(path, format!("{log}{limit}\n")).unwrap();
                monitor.read_events(&mut activity).unwrap();
                assert!(activity.idle.limited.is_some());
            }
            let expiry = monitor.held_expires_at;
            let count = std::sync::Arc::new(AtomicUsize::new(0));
            let reads = count.clone();
            let reply = move |request: &str, body: &[u8]| {
                if request != "POST /v2/anthropic/token" {
                    return None;
                }
                let observation: Value = serde_json::from_slice(body).unwrap();
                assert_eq!(observation["observe"], true);
                assert!(observation.get("previous_revision").is_none());
                let (revision, life) = match reads.fetch_add(1, Ordering::SeqCst) {
                    0 => (first, if first == "cached" { 28_800_000 } else { 0 }),
                    _ => (revision, extra_ms),
                };
                Some(json!({
                    "provider":"anthropic", "account_id":"a".repeat(64), "user_id":"synthetic",
                    "identity":{"account_uuid":"synthetic","organization_uuid":"synthetic"},
                    "access_token":"synthetic", "generation":2,
                    "scopes":[if revision=="wrong-scope" {"user:profile"} else {"user:inference"}],
                    "revision":revision, "expires_at":expiry + life,
                }))
            };
            with_monitor_server(&mut monitor, reply, |monitor, _| {
                let mut timing = renew::timing();
                timing.tick_ms = 50;
                let (stop, stopped) = std::sync::mpsc::channel();
                let start = Instant::now() - Duration::from_secs(600);
                let seed_quiet = |gate: &mut Gate| {
                    assert!(!gate.check_at(&activity.idle, Cause::Renewal, expiry, start));
                };
                let later_polls = AtomicUsize::new(0);
                let admission_time = |cause| {
                    // Failover can already be eligible. Keep ordinary renewal closed
                    // until the first request reaches the server.
                    if cause == Cause::Renewal {
                        let reads = count.load(Ordering::SeqCst);
                        if reads == 0 {
                            return start + Duration::from_secs(599);
                        }
                        if reads >= 2 {
                            later_polls.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    Instant::now()
                };
                let outcome = std::thread::scope(|scope| {
                    let watcher = scope.spawn(move || {
                        monitor.watch_with(stopped, timing, seed_quiet, admission_time)
                    });
                    let deadline = Instant::now() + Duration::from_secs(5);
                    // Reaching the second subsequent poll proves a full poll
                    // completed after the admission read without another request.
                    while Instant::now() < deadline && !exec::has_exited(child.0.id()) {
                        if !should_restart && later_polls.load(Ordering::SeqCst) >= 2 {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    let exited = exec::has_exited(child.0.id());
                    stop.send(()).unwrap();
                    assert_eq!(exited, should_restart, "{case}");
                    assert!(
                        should_restart || later_polls.load(Ordering::SeqCst) >= 2,
                        "no follow-up poll for {case}"
                    );
                    watcher.join().unwrap()
                });
                assert_eq!(
                    count.load(Ordering::SeqCst),
                    2,
                    "one read on admission for {case}"
                );
                assert_eq!(outcome.restart.is_some(), should_restart);
                if let Some(restart) = outcome.restart {
                    assert_eq!(restart.cause, Cause::Renewal);
                    assert_eq!(restart.session_id, "s");
                    assert!(matches!(restart.kind, RestartKind::Renew(a) if a.revision == "fresh"));
                }
            });
        }
    }

    #[cfg(all(unix, feature = "server"))]
    #[test]
    fn initially_invalid_weekly_evidence_does_not_start_failover() {
        use super::super::restart_gate::{Cause, Gate};

        if rerun_in_loopback_child("initially_invalid_weekly_evidence_does_not_start_failover") {
            return;
        }

        let (_home, mut child, mut monitor, mut activity) = admission_fixture();
        let failed_at = 1;
        activity.idle.since = Some(failed_at);
        activity.idle.limited = Some(("s".into(), failed_at));
        monitor.held_expires_at = i64::MAX;
        let mut gate = Gate::new(
            &monitor.paths.home,
            &monitor.directory,
            monitor.pid,
            &monitor.account.alias,
        );
        let quiet_at = Instant::now();
        assert!(!gate.check_at(
            &activity.idle,
            Cause::Failover,
            i64::MAX,
            quiet_at - Duration::from_secs(600)
        ));
        assert!(gate.check_at(&activity.idle, Cause::Failover, i64::MAX, quiet_at));

        let stale_usage = |request: &str, _: &[u8]| {
            request.starts_with("GET /v2/anthropic/usage?").then(|| {
                json!({
                    "data": {"five_hour": {"utilization": 0.0}, "seven_day": {
                        "utilization": 100.0, "resets_at": "9999-01-01T00:00:00Z"}},
                    "observed_at": 0, "next_retry_at": i64::MAX, "stale": true, "error": null
                })
            })
        };
        with_monitor_server(&mut monitor, stale_usage, |monitor, take_requests| {
            let target = monitor.failover_target(
                &mut activity,
                &mut gate,
                &super::super::renew::timing(),
                &mut Pending::default(),
                failed_at,
                now,
            );
            assert!(target.is_none());
            assert_eq!(
                take_requests(),
                [format!(
                    "GET /v2/anthropic/usage?account_id={}&cached=false",
                    monitor.account.account_id
                )]
            );
        });
        let server_dir = root(&monitor.paths);
        assert!(!server_dir.join("failovers.lock").exists());
        assert!(!server_dir.join("failovers.jsonl").exists());
        assert!(child.0.try_wait().unwrap().is_none());
    }

    /// `work` needs a login when `login_required`; `spare` has room and a grant with `scope`.
    #[cfg(all(unix, feature = "server"))]
    fn login_loss_server(
        monitor: &Monitor,
        login_required: bool,
        scope: &str,
    ) -> impl Fn(&str, &[u8]) -> Option<Value> + Send + Sync + use<> {
        let spare = Account {
            alias: "spare".into(),
            account_id: "b".repeat(64),
            ..monitor.account.clone()
        };
        let work = Account {
            available: !login_required,
            ..monitor.account.clone()
        };
        let accounts = json!([work, spare]);
        let grant = json!({
            "provider": "anthropic", "account_id": spare.account_id, "identity": spare.identity,
            "user_id": "synthetic", "access_token": "synthetic", "expires_at": i64::MAX,
            "scopes": [scope], "revision": "r", "generation": 1,
        });
        move |request, _| match request {
            "GET /v2/anthropic/accounts" => Some(accounts.clone()),
            "POST /v2/anthropic/token" => Some(grant.clone()),
            _ => Some(json!({
                "data": {
                    "five_hour": {"utilization": 10}, "seven_day": {"utilization": 20},
                    "extra_usage": {"is_enabled": false},
                },
                "observed_at": now(), "next_retry_at": i64::MAX, "stale": false, "error": null
            })),
        }
    }

    #[cfg(all(unix, feature = "server"))]
    #[test]
    fn a_quiet_session_moves_only_for_a_lost_login_within_the_failover_budget() {
        use super::super::restart_gate::{Cause, Gate};
        if rerun_in_loopback_child(
            "a_quiet_session_moves_only_for_a_lost_login_within_the_failover_budget",
        ) {
            return;
        }
        let hour = 3_600_000;
        for (login_required, moved_ago, scope, moves) in [
            (false, hour, "user:inference", false),
            (true, 0, "user:inference", false),
            (true, hour, "user:profile", false),
            (true, hour, "user:inference", true),
        ] {
            let (_home, _child, mut monitor, mut activity) = admission_fixture();
            monitor.held_expires_at = now() - 1;
            // Three failovers use up the budget of one hour.
            monitor.failover.as_mut().unwrap().moved_at = vec![now() - moved_ago; 3];
            let mut gate = Gate::new(
                &monitor.paths.home,
                &monitor.directory,
                monitor.pid,
                &monitor.account.alias,
            );
            let quiet_at = Instant::now();
            let expired = monitor.held_expires_at;
            gate.check_at(
                &activity.idle,
                Cause::Failover,
                expired,
                quiet_at - Duration::from_secs(600),
            );
            assert!(gate.check_at(&activity.idle, Cause::Failover, expired, quiet_at));
            let reply = login_loss_server(&monitor, login_required, scope);
            with_monitor_server(&mut monitor, reply, |monitor, _| {
                // An earlier attempt found no room.
                let mut pending = Pending {
                    login_notice: Some(monitor.no_room("needs login", "spare: 5h limit")),
                    ..Pending::default()
                };
                let timing = super::super::renew::timing();
                let target = monitor.login_target(&mut activity, &mut gate, &timing, &mut pending);
                assert_eq!(
                    target.map(|(account, _)| account.alias).as_deref(),
                    moves.then_some("spare")
                );
                // A spare that has room makes the notice wrong, even if its grant is unusable.
                let has_room = login_required && moved_ago == hour;
                assert_eq!(pending.login_notice.is_none(), has_room);
            });
            let moved = root(&monitor.paths).join("failovers.jsonl").exists();
            assert_eq!(moved, moves);
        }
    }

    #[cfg(all(unix, feature = "server"))]
    #[test]
    fn a_blocked_login_move_reads_no_accounts_until_the_blocker_clears() {
        use std::os::unix::process::CommandExt;
        if rerun_in_loopback_child(
            "a_blocked_login_move_reads_no_accounts_until_the_blocker_clears",
        ) {
            return;
        }
        for blocker in ["turn", "task", "hold", "exit"] {
            let (_home, _child, mut monitor, mut activity) = admission_fixture();
            monitor.held_expires_at = now() - 1;
            monitor.failover.as_mut().unwrap().moved_at.clear();
            // A cron fired and the turn ended just now. Neither wait may delay this move.
            activity.idle.since = Some(now());
            let transcript = monitor.directory.join("transcript.jsonl");
            let fire = json!({"type":"user","sessionId":"s","wakeupSource":"schedule_wakeup",
                "timestamp":chrono::Utc::now().to_rfc3339()});
            std::fs::write(&transcript, format!("{fire}\n")).unwrap();
            atomic(
                &monitor.directory.join("model-transcript.json"),
                &json!({"path":transcript,"session_id":"s"}),
            )
            .unwrap();
            let mut gate = super::super::restart_gate::Gate::new(
                &monitor.paths.home,
                &monitor.directory,
                monitor.pid,
                &monitor.account.alias,
            );
            let intent = monitor.directory.join("session-end-intent.1");
            let mut hold = None;
            let mut task = None;
            match blocker {
                "turn" => activity.idle.since = None,
                "task" => {
                    let uid = unsafe { libc::geteuid() };
                    let root = std::env::temp_dir().join(format!("claude-{uid}"));
                    std::fs::create_dir_all(&root).unwrap();
                    let scratch = tempfile::tempdir_in(root).unwrap();
                    let tasks = scratch.path().join("tasks");
                    std::fs::create_dir(&tasks).unwrap();
                    let output = std::fs::File::create(tasks.join("task.output")).unwrap();
                    let mut command = Command::new("/bin/sleep");
                    command.arg("30").stdout(output);
                    command.process_group(monitor.pid as i32);
                    task = Some((command.spawn().unwrap(), scratch));
                }
                "hold" => hold = Some(admission_hold(&monitor.paths.home, monitor.pid)),
                _ => atomic(&intent, &json!({"at":now(),"session_id":"s"})).unwrap(),
            }
            let reply = login_loss_server(&monitor, true, "user:inference");
            with_monitor_server(&mut monitor, reply, |monitor, take_requests| {
                let timing = super::super::renew::timing();
                let mut pending = Pending::default();
                let mut attempt = |activity: &mut Activity| {
                    let target = monitor.login_target(activity, &mut gate, &timing, &mut pending);
                    assert!(pending.login_retry_at > now(), "{blocker}");
                    target.map(|(account, _)| account.alias)
                };
                assert_eq!(attempt(&mut activity), None, "{blocker}");
                assert_eq!(take_requests(), [""; 0], "{blocker}");

                activity.idle.since = Some(now());
                if let Some((mut task, _scratch)) = task {
                    task.kill().unwrap();
                    task.wait().unwrap();
                }
                if let Some(hold) = hold {
                    std::fs::remove_file(hold).unwrap();
                }
                let _ = std::fs::remove_file(intent);
                assert_eq!(
                    attempt(&mut activity).as_deref(),
                    Some("spare"),
                    "{blocker}"
                );
                let requests = take_requests();
                assert_eq!(requests[0], "GET /v2/anthropic/accounts", "{blocker}");
            });
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_login_loss_needs_two_failed_token_reads_in_a_row() {
        let failed = |reason: &str| {
            anyhow::Error::from(ServerError {
                status: 503,
                reason: reason.into(),
            })
        };
        let lost = failed("account_unavailable_or_login_required");
        let mut pending = Pending::default();
        pending.token_failed(&lost);
        assert!(!pending.login_lost());
        pending.token_failed(&failed("persistence_failed"));
        pending.token_failed(&lost);
        assert!(!pending.login_lost(), "another error starts the count over");
        pending.token_failed(&lost);
        assert!(pending.login_lost());
    }

    #[cfg(unix)]
    #[test]
    fn clearing_a_login_notice_restores_the_saved_status() {
        let (_home, _child, monitor, _activity) = admission_fixture();
        let saved = || -> Value {
            serde_json::from_slice(&private_read(&monitor.directory.join("session.json")).unwrap())
                .unwrap()
        };
        for limit in [None, Some("work reached its usage limit".to_string())] {
            let mut pending = Pending {
                notice: limit.clone(),
                login_notice: Some(monitor.no_room("needs login", "spare: 5h limit")),
                ..Pending::default()
            };
            assert!(
                saved()["failover"]
                    .as_str()
                    .unwrap()
                    .contains("needs login")
            );
            monitor.clear_login_notice(&mut pending);
            assert!(pending.login_notice.is_none());
            assert_eq!(saved()["failover"].as_str(), limit.as_deref());
        }
    }

    #[cfg(all(unix, feature = "server"))]
    const STAGGER_FAILURE_AT: i64 = 1_000_000;

    #[cfg(all(unix, feature = "server"))]
    #[test]
    fn stagger_expiry_reserves_the_ready_target() {
        if rerun_in_loopback_child("stagger_expiry_reserves_the_ready_target") {
            return;
        }
        let (target, pending, records) = monitor_after_stagger(20);
        let (account, access) = target.expect("the ready target should be reserved on expiry");
        assert_eq!(account.alias, "spare");
        assert_eq!(access.account_id, account.account_id);
        assert!(pending.notice.is_none());
        assert_eq!(records.len(), 2);
        assert_eq!(
            records[1],
            super::super::failover::Record {
                at: records[0].at + super::super::failover::STAGGER_MS + 1,
                from: "work".into(),
                to: "spare".into(),
                session_id: "s".into(),
            }
        );
    }

    #[cfg(all(unix, feature = "server"))]
    #[test]
    fn stagger_expiry_reports_the_now_low_weekly_target() {
        if rerun_in_loopback_child("stagger_expiry_reports_the_now_low_weekly_target") {
            return;
        }
        let (target, pending, records) = monitor_after_stagger(85);
        assert!(target.is_none());
        assert_eq!(pending.handled, Some(STAGGER_FAILURE_AT));
        assert_eq!(
            pending.notice.as_deref(),
            Some(
                "work reached its usage limit and no other account has room now\nspare: low (week)\nTry: claudectl status"
            )
        );
        assert_eq!(records.len(), 1);
    }

    #[cfg(all(unix, feature = "server"))]
    fn monitor_after_stagger(
        retry_week: u8,
    ) -> (
        Option<(Account, Access)>,
        Pending,
        Vec<super::super::failover::Record>,
    ) {
        use super::super::failover::{Record, STAGGER_MS, record};
        use std::sync::{Arc, Mutex};

        let (_home, _child, mut monitor, mut activity) = admission_fixture();
        monitor.held_expires_at = i64::MAX;
        let failed_at = STAGGER_FAILURE_AT;
        activity.idle.since = Some(failed_at);
        activity.idle.limited = Some(("s".into(), failed_at));
        let mut gate = super::super::restart_gate::Gate::new(
            &monitor.paths.home,
            &monitor.directory,
            monitor.pid,
            &monitor.account.alias,
        );
        let previous = Record {
            at: failed_at - 1_000,
            from: "other".into(),
            to: "spare".into(),
            session_id: "previous".into(),
        };
        record(&monitor.paths, &previous).unwrap();
        let log = root(&monitor.paths).join("failovers.jsonl");
        let records = || {
            std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Record>(line).unwrap())
                .collect::<Vec<_>>()
        };
        let spare = Account {
            alias: "spare".into(),
            account_id: "b".repeat(64),
            ..monitor.account.clone()
        };
        let live_usage = |account: &Account| {
            format!(
                "GET /v2/anthropic/usage?account_id={}&cached=false",
                account.account_id
            )
        };
        let current_usage = live_usage(&monitor.account);
        let spare_usage = live_usage(&spare);
        let target_week = Arc::new(Mutex::new(20));
        let reply = {
            let accounts = json!([monitor.account, spare]);
            let grant = json!({
                "provider": "anthropic", "account_id": spare.account_id, "identity": spare.identity,
                "user_id": "synthetic", "access_token": "synthetic", "expires_at": i64::MAX,
                "scopes": ["user:inference"], "revision": "r", "generation": 1,
            });
            let (current_usage, spare_usage) = (current_usage.clone(), spare_usage.clone());
            let target_week = target_week.clone();
            move |request: &str, _: &[u8]| match request {
                "GET /v2/anthropic/accounts" => Some(accounts.clone()),
                "POST /v2/anthropic/token" => Some(grant.clone()),
                _ if request == current_usage || request == spare_usage => {
                    let used = if request == current_usage {
                        100
                    } else {
                        *target_week.lock().unwrap()
                    };
                    Some(json!({
                        "data": {
                            "five_hour": {"utilization": 10},
                            "seven_day": {"utilization": used, "resets_at": "9999-01-01T00:00:00Z"},
                            "extra_usage": {"is_enabled": false},
                        },
                        "observed_at": failed_at, "next_retry_at": i64::MAX, "stale": false, "error": null
                    }))
                }
                _ => None,
            }
        };

        with_monitor_server(&mut monitor, reply, |monitor, take_requests| {
            let mut pending = Pending::default();
            let timing = super::super::renew::timing();
            let mut tick = |pending: &mut Pending, at: i64| {
                monitor.failover_target(
                    &mut activity,
                    &mut gate,
                    &timing,
                    pending,
                    failed_at,
                    || at,
                )
            };
            let until = previous.at + STAGGER_MS;
            assert!(tick(&mut pending, failed_at).is_none());
            let first = take_requests();
            assert_eq!(first.first(), Some(&current_usage));
            assert!(first.contains(&spare_usage));
            assert!(!first.iter().any(|r| r == "POST /v2/anthropic/token"));
            assert!(pending.handled.is_none() && pending.notice.is_none());
            assert_eq!(records(), std::slice::from_ref(&previous));

            assert!(tick(&mut pending, until - 1).is_none());
            assert!(
                take_requests().is_empty(),
                "the stagger should suppress all remote reads"
            );
            assert!(pending.handled.is_none() && pending.notice.is_none());
            assert_eq!(records(), std::slice::from_ref(&previous));

            *target_week.lock().unwrap() = retry_week;
            let target = tick(&mut pending, until + 1);
            let retry = take_requests();
            assert_eq!(
                retry.first(),
                Some(&current_usage),
                "expiry requires fresh confirmation"
            );
            assert!(
                retry.contains(&spare_usage),
                "expiry requires fresh target usage"
            );
            let status: Value = serde_json::from_slice(
                &private_read(&monitor.directory.join("session.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(status["failover"].as_str(), pending.notice.as_deref());
            let records = records();
            assert_eq!(records.first(), Some(&previous));
            (target, pending, records)
        })
    }

    #[cfg(unix)]
    #[test]
    fn unknown_admission_does_not_consume_failover_deadline_or_accounting() {
        let (_home, mut child, monitor, mut activity) = admission_fixture();
        let mut gate = super::super::restart_gate::Gate::new(
            &monitor.paths.home,
            &monitor.directory,
            monitor.pid,
            &monitor.account.alias,
        );
        let mut pending = Pending::default();
        let target = monitor.failover_target(
            &mut activity,
            &mut gate,
            &super::super::renew::timing(),
            &mut pending,
            now(),
            now,
        );
        assert!(target.is_none());
        assert_eq!(pending.last_read, 0);
        assert!(pending.handled.is_none());
        assert_eq!(monitor.restarts, 1);
        assert_eq!(monitor.failover.as_ref().unwrap().last_hour(), 1);
        assert!(!root(&monitor.paths).join("failovers.lock").exists());
        assert!(!root(&monitor.paths).join("failovers.jsonl").exists());
        assert!(child.0.try_wait().unwrap().is_none());
    }
    #[cfg(unix)]
    #[test]
    fn a_failover_session_keeps_the_hook_copy_it_started_with() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().into());
        let identity = super::super::Identity {
            account_uuid: "a".into(),
            organization_uuid: "o".into(),
        };
        let account = |c: &str| Account {
            provider: "anthropic".into(),
            account_id: c.repeat(64),
            alias: c.into(),
            identity: identity.clone(),
            available: true,
        };
        let access = |a: &Account| Access {
            provider: "anthropic".into(),
            account_id: a.account_id.clone(),
            user_id: "u".into(),
            identity: identity.clone(),
            access_token: "synthetic".into(),
            expires_at: now() + 3_600_000,
            scopes: vec!["user:inference".into()],
            revision: "r".into(),
            generation: 1,
        };
        let (a, b) = (account("a"), account("b"));
        let first = Session::new(&paths, &a, access(&a)).unwrap();
        first.hook_settings().unwrap();
        let original = std::fs::read(first.directory().join("claudectl-hook")).unwrap();
        let next = Session::new(&paths, &b, access(&b)).unwrap();
        let settings = next.adopt_hook(&first).unwrap();
        let hook = next.directory().join("claudectl-hook");
        assert_eq!(std::fs::read(&hook).unwrap(), original);
        assert!(!first.directory().join("claudectl-hook").exists());
        let text = std::fs::read_to_string(settings).unwrap();
        assert!(text.contains(&hook.display().to_string()), "{text}");
        assert!(
            !text.contains(&first.directory().display().to_string()),
            "{text}"
        );
    }

    fn session_fixture() -> (tempfile::TempDir, Session) {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().into());
        let identity = super::super::Identity {
            account_uuid: "a".into(),
            organization_uuid: "o".into(),
        };
        let account = Account {
            provider: "anthropic".into(),
            account_id: "a".repeat(64),
            alias: "work".into(),
            identity: identity.clone(),
            available: true,
        };
        let access = Access {
            provider: "anthropic".into(),
            account_id: account.account_id.clone(),
            user_id: "u".into(),
            identity,
            access_token: "synthetic".into(),
            expires_at: now() + 3_600_000,
            scopes: vec!["user:inference".into()],
            revision: "r".into(),
            generation: 1,
        };
        let session = Session::new(&paths, &account, access).unwrap();
        (home, session)
    }

    #[cfg(unix)]
    #[test]
    fn dropping_a_session_drains_session_end_or_times_out_a_stuck_hook() {
        use super::super::restart_gate::{admission, signal_order};
        use std::sync::mpsc;

        for (phase, stuck) in [
            ("initial intent", false),
            ("signal", false),
            ("admission", false),
            ("signal", true),
            ("admission", true),
        ] {
            let (_home, session) = session_fixture();
            let dir = session.directory().to_owned();
            let status = dir.join("restart-status.json");
            atomic(&status, &json!({"at":1,"session_id":"s","deferred":true})).unwrap();
            let intent = dir.join(format!("session-end-intent.{}", std::process::id()));
            let lock = match phase {
                "initial intent" => {
                    // The native hook has published its first record, before hook-pending.
                    atomic(&intent, &json!({"at":2,"session_id":null})).unwrap();
                    None
                }
                "signal" => {
                    let order = signal_order(&dir, true).unwrap();
                    order.set_len(u64::from(stuck)).unwrap();
                    Some(order)
                }
                _ => Some(admission(&dir).unwrap()),
            };
            let directory = &dir;
            let sessions = directory.parent().unwrap();
            std::thread::scope(|scope| {
                let (resume, paused) = mpsc::channel();
                let hook = scope.spawn(move || {
                    paused.recv().unwrap();
                    let session_end = !(phase == "admission" && stuck);
                    let input: &[u8] = if session_end {
                        br#"{"hook_event_name":"SessionEnd","session_id":"s","reason":"other"}"#
                    } else {
                        br#"{"hook_event_name":"Stop","session_id":"s","transcript_path":"chat.jsonl"}"#
                    };
                    super::super::renew::hook_from(sessions, directory, input, 2, session_end)
                });
                if lock.is_some() {
                    resume.send(()).unwrap();
                    let ready = || match phase {
                        "signal" => private_read(&intent)
                            .ok()
                            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                            .is_some_and(|v| v["session_id"] == "s"),
                        _ => dir.join("hook.lock.opened").exists(),
                    };
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !ready() {
                        assert!(Instant::now() < deadline, "hook did not reach {phase}");
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
                let (finished, dropped) = mpsc::channel();
                let release = scope.spawn(move || {
                    let wait = Duration::from_millis(if stuck { 5_000 } else { 50 });
                    let early = dropped.recv_timeout(wait).is_ok();
                    if lock.is_none() {
                        resume.send(()).unwrap();
                    }
                    drop(lock);
                    early
                });
                drop(session);
                let _ = finished.send(());
                assert_eq!(release.join().unwrap(), stuck, "teardown at {phase}");
                let result = hook.join().unwrap();
                if stuck {
                    assert!(result.is_err(), "late hook published after teardown");
                } else {
                    result.unwrap();
                }
            });
            assert!(!status.try_exists().unwrap());
            assert!(
                !dir.try_exists().unwrap(),
                "SessionEnd recreated the run directory"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_turn_identifies_the_session_before_a_missing_log_and_another_sessions_exit() {
        let (_home, session) = session_fixture();
        let dir = session.directory();
        let log = dir.join("events");
        std::fs::write(
            &log,
            "{\"at\":1,\"event\":\"UserPromptSubmit\",\"session_id\":\"a\"}\n",
        )
        .unwrap();
        let mut outcome = Outcome {
            restart: Some(Restart {
                kind: RestartKind::Renew(session.current.clone()),
                session_id: "a".into(),
                cause: super::super::restart_gate::Cause::AuthRecovery,
                revisions: Default::default(),
                continuation_cap: false,
                auth_recovery: true,
            }),
            ..Default::default()
        };
        read_new_events(&log, &mut outcome.activity).unwrap();
        assert_eq!(outcome.activity.idle.session.as_deref(), Some("a"));
        super::super::renew::record_hook(
            dir.parent().unwrap(),
            dir,
            r#"{"hook_event_name":"SessionEnd","session_id":"b","reason":"prompt_input_exit"}"#,
            2,
        )
        .unwrap();
        std::fs::remove_file(log).unwrap();
        assert!(!outcome.restart_after_teardown(dir).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn reobserves_the_same_account_when_the_successor_expires_during_teardown() {
        let (_home, mut session) = session_fixture();
        let mut expired = session.current.clone();
        expired.revision = "admitted".into();
        expired.expires_at = now() - 1;
        let mut current = session.current.clone();
        current.revision = "fresh".into();
        let account = session.account.account_id.clone();
        let mut attempt = super::super::restart_gate::RecoveryAttempt::new(
            &session.home,
            session.directory(),
            "s",
            super::super::restart_gate::Cause::AuthRecovery,
            Default::default(),
        );
        let mut supplied = Some(current);
        assert_eq!(
            session
                .renew_after_stop(
                    expired,
                    true,
                    |id| {
                        assert_eq!(id, account);
                        Ok(supplied
                            .take()
                            .expect("one observation of the same account"))
                    },
                    &mut attempt
                )
                .unwrap(),
            None
        );
        attempt.disarm();
        assert_eq!(session.revision(), "fresh");
    }

    #[cfg(unix)]
    #[test]
    fn adopts_a_replacement_for_a_rejected_grant_with_equal_or_shorter_lifetime() {
        for lifetime_delta in [0, -60_000] {
            let (_home, mut session) = session_fixture();
            let mut replacement = session.current.clone();
            replacement.revision = "replacement".into();
            replacement.expires_at += lifetime_delta;
            assert!(session.check_successor(&replacement, false).is_err());
            let mut attempt = super::super::restart_gate::RecoveryAttempt::new(
                &session.home,
                session.directory(),
                "s",
                super::super::restart_gate::Cause::AuthRecovery,
                Default::default(),
            );
            assert_eq!(
                session
                    .renew_after_stop(
                        replacement,
                        true,
                        |_| unreachable!("unexpired successor"),
                        &mut attempt
                    )
                    .unwrap(),
                None
            );
            attempt.disarm();
            assert_eq!(session.revision(), "replacement");
        }
    }

    #[test]
    fn the_child_is_marked_as_a_server_run_session() {
        let (home, session) = session_fixture();
        let paths = Paths::from_home(home.path().into());
        let command = session.command(Path::new("/bin/true"), &[]).unwrap();
        let env: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        // The marker names this session's directory; a nested run checks it (preflight).
        assert_eq!(
            env.get(std::ffi::OsStr::new(SERVER_RUN_ENV))
                .copied()
                .flatten(),
            Some(session.directory().as_os_str())
        );
        let marker = session.directory().as_os_str();
        let token = std::ffi::OsStr::new("synthetic");
        // A live session's own token is accepted.
        assert!(own_session_token(&paths, Some(marker), Some(token)));
        // Another token, a missing marker, or a marker outside the sessions root is not.
        assert!(!own_session_token(
            &paths,
            Some(marker),
            Some("other".as_ref())
        ));
        assert!(!own_session_token(&paths, None, Some(token)));
        let forged = home.path().join("forged");
        std::fs::create_dir_all(&forged).unwrap();
        std::fs::write(
            forged.join("token.sha256"),
            serde_json::to_vec(&sha256_hex(b"synthetic")).unwrap(),
        )
        .unwrap();
        std::fs::write(forged.join("owner.lock"), "").unwrap();
        assert!(!own_session_token(
            &paths,
            Some(forged.as_os_str()),
            Some(token)
        ));
        // A session that ended (its lease released) no longer vouches for the token, even
        // when its files are still on disk.
        let kept = session.directory().with_extension("kept");
        std::fs::create_dir_all(&kept).unwrap();
        for file in ["token.sha256", "owner.lock"] {
            std::fs::copy(session.directory().join(file), kept.join(file)).unwrap();
        }
        assert!(!own_session_token(
            &paths,
            Some(kept.as_os_str()),
            Some(token)
        ));
        drop(command);
        let directory = session.directory().to_path_buf();
        drop(session);
        assert!(!own_session_token(
            &paths,
            Some(directory.as_os_str()),
            Some(token)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_event_log_is_an_error_and_keeps_no_new_idle_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events");
        std::fs::write(
            &log,
            "{\"at\":1,\"event\":\"SessionStart\",\"session_id\":\"s\"}\n{\"at\":2,\"event\":\"Stop\",\"session_id\":\"s\"}\n",
        )
        .unwrap();
        let mut activity = Activity::default();
        read_new_events(&log, &mut activity).unwrap();
        assert_eq!(activity.idle.since, Some(2));
        // The log becomes unreadable (here: replaced by a directory) while a prompt runs.
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir(&log).unwrap();
        assert!(read_new_events(&log, &mut activity).is_err());
        // Missing after events were seen is an error too.
        std::fs::remove_dir(&log).unwrap();
        assert!(read_new_events(&log, &mut activity).is_err());
        // Missing before any event is no error.
        assert!(read_new_events(&log, &mut Activity::default()).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn an_unnamed_exit_stops_the_current_conversation() {
        let root = tempfile::tempdir().unwrap();
        let log = root.path().join("events");
        for session_id in [Value::Null, json!("")] {
            let end = json!({"event":"SessionEnd","session_id":session_id,"at":2});
            std::fs::write(
                &log,
                format!(
                    "{}\n{end}\n",
                    json!({"event":"SessionStart","session_id":"s","at":1})
                ),
            )
            .unwrap();
            let mut activity = Activity::default();
            read_new_events(&log, &mut activity).unwrap();
            assert_eq!(
                activity.idle.ended.map(|(intent, _)| intent),
                Some(super::super::renew::SessionEnd::Stop)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_checked_copy_is_what_runs_when_the_source_is_swapped_mid_check() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().into());
        let source = home.path().join("claude");
        std::fs::write(&source, b"checked build").unwrap();
        let original = exec::sha256_file(&source).unwrap();
        let build = qualified_build(&paths, &source, |snapshot, digest| {
            std::fs::write(&source, b"swapped build").unwrap();
            assert_eq!(exec::sha256_file(snapshot).unwrap(), digest);
            Ok(true)
        })
        .unwrap();
        assert_eq!(build.digest, original);
        assert_eq!(
            std::fs::read(build.snapshot.executable()).unwrap(),
            b"checked build"
        );
        // The swapped source is not qualified by that check.
        let swapped = exec::sha256_file(&source).unwrap();
        assert!(!super::super::qualify::known(&paths, &swapped).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_launch_removes_build_copies_of_dead_launches_and_keeps_live_ones() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().into());
        let builds = root(&paths).join("builds");
        let mut dead = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = dead.id();
        dead.wait().unwrap();
        let stale = builds.join(format!("build-{dead_pid}-old"));
        let live = builds.join(format!("build-{}-busy", std::process::id()));
        for dir in [&stale, &live] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("claude"), b"copy").unwrap();
        }
        let source = home.path().join("claude");
        std::fs::write(&source, b"build").unwrap();
        let build = snapshot_build(&paths, &source).unwrap();
        assert!(!stale.exists(), "a dead launch's copy stays");
        assert!(live.exists(), "a live launch's copy was removed");
        assert!(build.snapshot.executable().exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_build_that_fails_its_first_check_is_refused_before_any_server_call() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().into());
        let source = home.path().join("claude");
        std::fs::write(&source, b"bad build").unwrap();
        assert!(qualified_build(&paths, &source, |_, _| Ok(false)).is_err());
    }

    #[test]
    fn host_user_settings_cannot_override_the_server_token_or_endpoint() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().into());
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        let check = |own, inherited: &[&str]| {
            let inherited = inherited.iter().map(OsString::from);
            preflight_with(&paths, cwd.path(), &[], own, inherited)
        };
        assert!(check(false, &[]).is_ok());
        assert!(check(false, &["CLAUDE_CODE_OAUTH_TOKEN"]).is_err());
        assert!(check(true, &["CLAUDE_CODE_OAUTH_TOKEN"]).is_ok());
        assert!(check(true, &["CLAUDE_CONFIG_DIR"]).is_err());
        for settings in [
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://example.invalid"}}"#,
            r#"{"env":{"CLAUDE_CODE_OAUTH_TOKEN":"synthetic-other"}}"#,
            r#"{"apiKeyHelper":"/bin/echo synthetic"}"#,
        ] {
            std::fs::write(home.path().join(".claude/settings.json"), settings).unwrap();
            assert!(check(false, &[]).is_err(), "{settings}");
        }
    }
}

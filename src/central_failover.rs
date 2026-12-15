//! SAW-12693: `claudectl run` resumes the Claude session on another server account when the
//! account reaches a usage limit. A turn that fails with `rate_limit` (the StopFailure hook)
//! starts it; a fresh usage read must show a full window; the next account has room, never
//! bills, and is not crowded (the guide's 50% cap).
use super::*;
use std::{collections::HashMap, ffi::OsString};

/// What a fresh usage read says about a `rate_limit` turn failure.
#[derive(Debug, PartialEq)]
pub(super) enum Confirm {
    /// A full window: the account is at a usage limit.
    Limit { weekly_until: Option<i64> },
    /// No current confirmation yet: ask again.
    NotYet,
    /// Observed after the failure without a full window: a short throttle, never a switch.
    Throttle,
}

/// Whether `usage` confirms the limit a turn hit at `failed_at` (ms).
pub(super) fn confirm_with_clock(
    usage: &Usage,
    failed_at: i64,
    clock: impl FnOnce() -> i64,
) -> Confirm {
    let parsed = usage
        .data
        .clone()
        .and_then(|d| serde_json::from_value::<crate::api::UsageResponse>(d).ok());
    let (Some(parsed), Some(observed_at)) = (parsed, usage.observed_at) else {
        return Confirm::NotYet;
    };
    if usage.stale || usage.error.is_some() {
        return Confirm::NotYet;
    }
    let windows = crate::accounts::windows(&parsed);
    // A cached weekly limit remains proof until the next poll or its known
    // reset. When several windows are full, recheck at the earliest deadline.
    let at = clock();
    let weekly_until = windows
        .iter()
        .filter(|window| window.is_weekly() && window.used >= Some(100.0))
        .filter_map(|window| window.resets_at)
        .map(|reset| usage.next_retry_at.min(reset.saturating_mul(1_000)))
        .filter(|until| *until > at)
        .min();
    if observed_at < failed_at && weekly_until.is_none() {
        return Confirm::NotYet;
    }
    match crate::accounts::state(&windows) {
        crate::accounts::State::Limit { .. } => Confirm::Limit { weekly_until },
        crate::accounts::State::Unknown => Confirm::NotYet,
        _ => Confirm::Throttle,
    }
}

/// Why a session leaves its account, as the notices say it.
pub(super) const USAGE_LIMIT: &str = "reached its usage limit";
pub(super) const NEEDS_LOGIN: &str = "needs login (login_required)";

/// Whether the server's own account or usage state says `alias` needs an interactive login.
/// A failed read says nothing.
pub(super) fn needs_login(rows: &[ServerRow], alias: &str) -> bool {
    rows.iter()
        .find(|row| row.alias.eq_ignore_ascii_case(alias))
        .is_some_and(|row| {
            let usage = row.usage.as_ref().ok();
            match usage.and_then(|usage| usage.error.as_deref()) {
                Some("login_required") => true,
                // Not ready, but the server can still verify the token that it holds.
                Some("account_unverified") => false,
                _ => !row.available,
            }
        })
}

/// One account switch, kept on disk: the stagger rule reads the recent ones of every run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Record {
    pub at: i64,
    pub from: String,
    pub to: String,
    pub session_id: String,
}

/// No new failover onto an account that got one this recently (ms): tabs that hit a limit
/// together spread out instead of all landing on the same account.
pub(super) const STAGGER_MS: i64 = 60_000;

fn records_path(paths: &Paths) -> PathBuf {
    root(paths).join("failovers.jsonl")
}

/// Append one switch record.
pub(super) fn record(paths: &Paths, record: &Record) -> Result<()> {
    private_dir(&root(paths))?;
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(records_path(paths))?;
    writeln!(file, "{}", serde_json::to_string(record)?)?;
    Ok(())
}

/// The switch records of the last `within` ms. A missing or damaged file reads as none.
pub(super) fn recent(paths: &Paths, now: i64, within: i64) -> Vec<Record> {
    std::fs::read_to_string(records_path(paths))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Record>(line).ok())
        // Allow one window of clock skew so a small backwards step cannot release
        // a fresh reservation. An implausible timestamp must not stall a session.
        .filter(|r| r.at <= now.saturating_add(within) && now.saturating_sub(r.at) < within)
        .collect()
}

/// Live `server run` sessions on this machine per alias (a held `owner.lock`), without the
/// session in `own`.
pub(super) fn live_sessions(paths: &Paths, own: &Path) -> HashMap<String, usize> {
    let mut live = HashMap::new();
    let own = own.canonicalize().ok();
    let entries = std::fs::read_dir(root(paths).join("sessions"))
        .into_iter()
        .flatten()
        .flatten();
    for entry in entries {
        let dir = entry.path();
        let is_session = entry.file_name().to_string_lossy().starts_with("run-");
        if !is_session || dir.canonicalize().ok() == own {
            continue;
        }
        // A lease that can be taken has no live owner.
        let Ok(lock) = File::open(dir.join("owner.lock")) else {
            continue;
        };
        if lock.try_lock().is_ok() {
            continue;
        }
        let alias = std::fs::read(dir.join("session.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|v| v["alias"].as_str().map(str::to_owned));
        if let Some(alias) = alias {
            *live.entry(alias).or_default() += 1;
        }
    }
    live
}

/// A failover target must have Ready included capacity before stagger can matter.
/// Reasons use only account and window metadata, never a provider error body.
fn eligible_target(
    row: &ServerRow,
    tried: &[String],
    live: &HashMap<String, usize>,
    total: usize,
) -> Result<crate::accounts::Candidate, String> {
    use crate::accounts::{State, state};
    if tried
        .iter()
        .any(|alias| alias.eq_ignore_ascii_case(&row.alias))
    {
        return Err("already tried".into());
    }
    if !row.available {
        return Err("unavailable".into());
    }
    let usage = row.usage.as_ref().map_err(|_| "usage unavailable")?;
    if usage.error.is_some() || usage.data.is_none() {
        return Err("usage unavailable".into());
    }
    if usage.stale {
        return Err("stale usage".into());
    }
    let (account, extra_usage) = candidate_with_extra_usage(row);
    if !account.fresh {
        return Err("usage unavailable".into());
    }
    if account.billed {
        return Err(match extra_usage {
            Some(true) => "extra usage enabled",
            _ => "extra usage unknown",
        }
        .into());
    }
    match state(&account.windows) {
        State::Limit { window, .. } => return Err(format!("{window} limit")),
        State::Low { window } => return Err(format!("low ({window})")),
        State::Unknown => return Err("5h or weekly usage missing".into()),
        State::Ready => {}
    }
    let after = 1 + live
        .iter()
        .filter(|(alias, _)| alias.eq_ignore_ascii_case(&row.alias))
        .map(|(_, count)| count)
        .sum::<usize>();
    if total >= 2 && after * 2 > total {
        return Err(format!("crowded ({after}/{total} live sessions)"));
    }
    Ok(account)
}

/// The account to move to: a fresh, never-billed account in the Ready state (not Low, not
/// at a limit), not the current or an already tried one, not a recent failover target, and
/// not one that would then hold more than half of the live sessions. The cap is best-effort:
/// failovers take the records lock (`reserve`), but a plain `claudectl run` starts without it
/// and never applies the cap, so a run that starts meanwhile is not counted.
fn choose_and_take<T>(
    rows: &[ServerRow],
    current: &str,
    tried: &[String],
    live: &HashMap<String, usize>,
    recent: &[Record],
    take: impl FnOnce(&str) -> Option<T>,
) -> Reserved<T> {
    // This session moves too: it counts on the target after the switch.
    let total = live.values().sum::<usize>() + 1;
    let mut candidates = Vec::new();
    let mut rejected = Vec::new();
    let mut retry_at: Option<i64> = None;
    for row in rows
        .iter()
        .filter(|r| !r.alias.eq_ignore_ascii_case(current))
    {
        let account = match eligible_target(row, tried, live, total) {
            Ok(account) => account,
            Err(reason) => {
                rejected.push(format!("{}: {reason}", row.alias));
                continue;
            }
        };
        if let Some(last) = recent
            .iter()
            .filter(|r| r.to.eq_ignore_ascii_case(&row.alias))
            .map(|r| r.at)
            .max()
        {
            let until = last.saturating_add(STAGGER_MS);
            retry_at = Some(retry_at.map_or(until, |at| at.min(until)));
        } else {
            candidates.push(account);
        }
    }
    let Some(index) = crate::accounts::best(&candidates) else {
        return match retry_at {
            Some(until) => Reserved::StaggeredUntil(until),
            None if rejected.is_empty() => Reserved::NoRoom("no other server accounts".into()),
            None => Reserved::NoRoom(rejected.join("; ")),
        };
    };
    let alias = &candidates[index].name;
    match take(alias) {
        Some(taken) => Reserved::Taken(alias.clone(), taken),
        None => Reserved::NotTaken,
    }
}

/// The prompt a moved session resumes with, so the failed turn continues.
pub(super) const RECOVERY_PROMPT: &str = "Continue the previous request.";

/// Scalar options already trusted for the optional recovery note.
const NOTE_VALUE_FLAGS: &[&str] = &[
    "--agent",
    "--agents",
    "--append-system-prompt",
    "--append-system-prompt-file",
    "--autocompact",
    "--debug-file",
    "--effort",
    "--environment",
    "--fallback-model",
    "--input-format",
    "--json-schema",
    "--max-budget-usd",
    "--model",
    "-n",
    "--name",
    "--output-format",
    "--permission-mode",
    "--permission-prompts",
    "--plugin-dir",
    "--plugin-url",
    "--remote-control-session-name-prefix",
    "--system-prompt",
    "--system-prompt-file",
    "--system-prompt-snapshot",
];

// Additional scalar options from Claude Code 2.1.332's root option declarations.
// Preserve their values without expanding when the legacy optional note is sent.
const OTHER_VALUE_FLAGS: &[&str] = &[
    "--advisor",
    "--agent-color",
    "--agent-id",
    "--agent-name",
    "--agent-type",
    "--append-subagent-system-prompt",
    "--append-subagent-system-prompt-file",
    "--attach-serve",
    "--client-data-url",
    "--correlation-id",
    "--deep-link-cwd-b64",
    "--deep-link-last-fetch",
    "--deep-link-repo",
    "--fast-mode",
    "--forward-home-settings",
    "--inherit-permission-mode",
    "--initialize-fields",
    "--lead-verify-key",
    "--managed-settings",
    "--max-thinking-tokens",
    "--max-turns",
    "--messaging-socket-path",
    "--metadata",
    "--on-branch",
    "--parent-session-id",
    "--permission-prompt-tool",
    "--plan-mode-instructions",
    "--plugin-dir-no-mcp",
    "--pool",
    "--prefill",
    "--prefill-b64",
    "--proactivity",
    "--project-config-root",
    "--ref",
    "--resume-drops-turn",
    "--resume-session-at",
    "--rewind-files",
    "--runner-declares",
    "--sdk-url",
    "--session-began-as-copy",
    "--setting-sources",
    "--settings",
    "--task-budget",
    "--team-name",
    "--teammate-mode",
    "--thinking",
    "--thinking-display",
    "--watch-artifact",
    "--watch-artifact-no-autoreact",
    "--workload",
];

pub(super) fn takes_one_value(flag: &str) -> bool {
    NOTE_VALUE_FLAGS.contains(&flag) || OTHER_VALUE_FLAGS.contains(&flag)
}

/// Resume on the new account without resubmitting the original prompt.
pub(super) fn resume_args(args: &[OsString], session: &str) -> Result<Vec<OsString>> {
    prompted_resume(args, session, RECOVERY_PROMPT)
}

/// Drop the launch prompt. Keep the optional recovery note only for launches that did not
/// supply a prompt or loose values to variadic or optional flags.
pub(super) fn prompted_resume(
    args: &[OsString],
    session: &str,
    prompt: &str,
) -> Result<Vec<OsString>> {
    let (mut args, allow_note) = resumed_options(args, session)?;
    if allow_note {
        args.push(prompt.into());
    }
    Ok(args)
}

/// Card recovery requires a delivered prompt, even with variadic flags or an initial
/// user prompt. Preserve option values and deliver only the generated prompt after `--`.
pub(super) fn required_prompted_resume(
    args: &[OsString],
    session: &str,
    recovery: String,
) -> Result<Vec<OsString>> {
    let (mut args, _) = resumed_options(args, session)?;
    args.extend(["--".into(), recovery.into()]);
    Ok(args)
}

/// Resume the existing conversation without submitting the original task again.
pub(super) fn unprompted_resume(args: &[OsString], session: &str) -> Result<Vec<OsString>> {
    Ok(resumed_options(args, session)?.0)
}

/// A failed resume may start fresh. Delimit the initial request so dropping a selector
/// or replacing the launch model cannot turn it into an option value.
pub(super) fn fresh_args(args: &[OsString]) -> Result<Vec<OsString>> {
    let mut launch = parse_launch_args(args)?;
    if let Some(prompt) = launch.prompt {
        launch.args.extend(["--".into(), prompt.clone()]);
    }
    Ok(launch.args)
}

struct LaunchArgs<'a> {
    args: Vec<OsString>,
    prompt: Option<&'a OsString>,
    allow_note: bool,
}

fn resumed_options(args: &[OsString], session: &str) -> Result<(Vec<OsString>, bool)> {
    let mut launch = parse_launch_args(args)?;
    launch.args.extend(["--resume".into(), session.into()]);
    Ok((launch.args, launch.allow_note && launch.prompt.is_none()))
}

fn parse_launch_args(args: &[OsString]) -> Result<LaunchArgs<'_>> {
    // These consume all following non-option values.
    const MANY: &[&str] = &[
        "--add-dir",
        "--allowedTools",
        "--allowed-tools",
        "--disallowedTools",
        "--disallowed-tools",
        "--betas",
        "--channels",
        "--dangerously-load-development-channels",
        "--file",
        "--mcp-config",
        "--tools",
    ];
    const OPTIONAL: &[&str] = &[
        "--cloud",
        "-d",
        "--debug",
        "--from-pr",
        "--prompt-suggestions",
        "--rc",
        "--remote",
        "--remote-control",
        "--teleport",
        "-w",
        "--worktree",
    ];
    let mut options = Vec::new();
    let mut original = None;
    let mut allow_note = true;
    let mut rest = args.iter().peekable();
    while let Some(arg) = rest.next() {
        if arg == "--" {
            for value in rest {
                if original.replace(value).is_some() {
                    bail!("Claude launch has more than one positional prompt");
                }
            }
            break;
        }
        if super::renew::looks_like_option(arg) {
            let text = arg.to_string_lossy();
            if super::renew::omit_session_arg(&text, &mut rest)? {
                continue;
            }
            options.push(arg.clone());
            let (flag, assigned) = text
                .split_once('=')
                .map_or((text.as_ref(), false), |(flag, _)| (flag, true));
            if MANY.contains(&flag) {
                while let Some(value) = rest.next_if(|next| !super::renew::looks_like_option(next))
                {
                    options.push(value.clone());
                    allow_note = false;
                }
            } else if !assigned && takes_one_value(flag) {
                options.push(rest.next().context("Claude option has no value")?.clone());
                allow_note &= NOTE_VALUE_FLAGS.contains(&flag);
            } else if !assigned
                && OPTIONAL.contains(&flag)
                && let Some(value) = rest.next_if(|next| !super::renew::looks_like_option(next))
            {
                options.push(value.clone());
                allow_note = false;
            }
        } else if original.replace(arg).is_some() {
            bail!("Claude launch has more than one positional prompt");
        }
    }
    Ok(LaunchArgs {
        args: options,
        prompt: original,
        allow_note,
    })
}

/// The time limit for confirming one limit. It starts when Claude is first idle enough to
/// move (the idle gate), not at the failure: a user who typed after the error still gets the
/// full window once the terminal is quiet. A confirmed stagger starts the next
/// confirmation window at the target's retry time.
#[derive(Default)]
pub(super) struct Deadline {
    failure: Option<i64>,
    confirm_from: i64,
}
impl Deadline {
    /// A confirmed limit can wait for a target. Reconfirm after that target's
    /// stagger ends, even if the first confirmation arrived near its deadline.
    pub(super) fn wait_until(&mut self, until: i64) {
        self.confirm_from = until;
    }

    pub(super) fn waiting(&self, failed_at: i64, now: i64) -> bool {
        self.failure == Some(failed_at) && now < self.confirm_from
    }

    /// Called on each admitted tick. A new failure gets its own confirmation window.
    pub(super) fn expired(&mut self, failed_at: i64, now: i64) -> bool {
        if self.failure != Some(failed_at) {
            self.failure = Some(failed_at);
            self.confirm_from = now;
        }
        now.saturating_sub(self.confirm_from) > CONFIRM_FOR_MS
    }
}
/// How long a limit may wait for a usage read that confirms it (ms): the server reads the
/// provider at most every 5 minutes.
pub(super) const CONFIRM_FOR_MS: i64 = 6 * 60_000;

/// Choose the account to move to and record the switch, under a lock on this machine's
/// records: sessions that hit the limit together then see each other's choice (the stagger
/// and the 50% cap), instead of all choosing the same account.
/// What `reserve` found.
#[derive(Debug, PartialEq)]
pub(super) enum Reserved<T> {
    /// The account to move to, taken and recorded.
    Taken(String, T),
    /// Why each other account was rejected, for the terminal notice.
    NoRoom(String),
    /// The earliest time an otherwise eligible target clears its stagger.
    StaggeredUntil(i64),
    /// An account has room but could not be taken now (no token): try again.
    NotTaken,
}

/// `take` gets the chosen account ready (its token); only a taken account is recorded.
/// Sample the clock under the lock, then date the record after a successful take.
pub(super) fn reserve<T>(
    paths: &Paths,
    rows: &[ServerRow],
    current: &str,
    tried: &[String],
    (own, session_id): (&Path, &str),
    clock: impl Fn() -> i64,
    take: impl FnOnce(&str) -> Option<T>,
) -> Result<Reserved<T>> {
    private_dir(&root(paths))?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock = options.open(root(paths).join("failovers.lock"))?;
    lock.lock()?;
    let live = live_sessions(paths, own);
    let recent = recent(paths, clock(), STAGGER_MS);
    let reservation = choose_and_take(rows, current, tried, &live, &recent, take);
    if let Reserved::Taken(to, _) = &reservation {
        record(
            paths,
            &Record {
                at: clock(),
                from: current.to_string(),
                to: to.clone(),
                session_id: session_id.to_string(),
            },
        )?;
    }
    Ok(reservation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fable_usage;

    fn usage(data: Value, observed_at: i64, stale: bool) -> Usage {
        Usage {
            data: Some(data),
            observed_at: Some(observed_at),
            next_retry_at: 0,
            stale,
            error: None,
        }
    }
    fn full() -> Value {
        json!({"five_hour": {"utilization": 100.0}, "seven_day": {"utilization": 40.0},
            "extra_usage": {"is_enabled": false}})
    }
    fn room(five: f64, week: f64) -> Value {
        json!({"five_hour": {"utilization": five}, "seven_day": {"utilization": week},
            "extra_usage": {"is_enabled": false}})
    }
    fn row(alias: &str, data: Value) -> ServerRow {
        ServerRow {
            alias: alias.into(),
            available: true,
            usage: Ok(usage(data, now(), false)),
        }
    }

    #[test]
    fn an_unverified_account_does_not_need_a_login() {
        for (available, error, expected) in [
            (true, None, false),
            (true, Some("login_required"), true),
            (false, Some("login_required"), true),
            (false, Some("account_unverified"), false),
            // An older server reports only that the account is not ready.
            (false, None, true),
            (false, Some("usage_unavailable"), true),
        ] {
            let mut work = row("work", room(10.0, 10.0));
            work.available = available;
            work.usage.as_mut().unwrap().error = error.map(str::to_owned);
            assert_eq!(
                needs_login(&[work], "WORK"),
                expected,
                "{available} {error:?}"
            );
        }
        let mut unread = row("work", full());
        unread.available = false;
        unread.usage = Err("private transport detail".into());
        assert!(needs_login(&[unread], "work"));
    }

    fn fable_cache() -> Usage {
        serde_json::from_value(fable_usage::captured()).unwrap()
    }

    // 03:12:16 UTC, just after the fixture's 03:12:15.521 observation.
    const FAILED_AT: i64 = 1_797_304_336_000;

    fn confirm_cache(usage: &Usage) -> Confirm {
        confirm_with_clock(usage, FAILED_AT, || FAILED_AT)
    }

    #[test]
    fn cached_fable_limit_confirms_before_the_next_poll() {
        assert_eq!(
            confirm_cache(&fable_cache()),
            Confirm::Limit {
                weekly_until: Some(1_797_304_635_457)
            }
        );
    }

    #[test]
    fn cached_opus_and_sonnet_limits_confirm_until_their_reset() {
        for model in ["seven_day_opus", "seven_day_sonnet"] {
            let mut usage = fable_cache();
            let data = usage.data.as_mut().unwrap();
            fable_usage::scoped_limit(data)["percent"] = 40.into();
            data[model] = json!({"utilization": 100, "resets_at": "2026-12-15T03:15:00Z"});
            assert_eq!(
                confirm_cache(&usage),
                Confirm::Limit {
                    weekly_until: Some(1_797_304_500_000)
                },
                "{model}"
            );
        }
    }

    #[test]
    fn multiple_full_weekly_windows_use_the_earliest_future_reset_or_poll() {
        let mut usage = fable_cache();
        let data = usage.data.as_mut().unwrap();
        data["seven_day"] = json!({"utilization": 100, "resets_at": "2026-12-14T03:15:00Z"});
        data["seven_day_sonnet"] = json!({"utilization": 100, "resets_at": "2026-12-15T03:15:00Z"});
        assert_eq!(
            confirm_cache(&usage),
            Confirm::Limit {
                weekly_until: Some(1_797_304_500_000)
            }
        );
    }

    #[test]
    fn fable_needs_a_future_reset_to_confirm_an_older_observation() {
        for reset in [
            Some("2026-12-15T03:12:15Z"),
            Some("2026-12-15T03:12:16Z"),
            None,
        ] {
            let mut usage = fable_cache();
            let data = usage.data.as_mut().unwrap();
            fable_usage::scoped_limit(data)["resets_at"] = json!(reset);
            if reset.is_none() {
                data["seven_day"]["resets_at"] = Value::Null;
            }
            assert_eq!(confirm_cache(&usage), Confirm::NotYet, "{reset:?}");
            usage.observed_at = Some(FAILED_AT);
            assert_eq!(confirm_cache(&usage), Confirm::Limit { weekly_until: None });
        }
    }

    #[test]
    fn five_hour_limit_requires_a_fresh_observation() {
        let mut usage = fable_cache();
        let data = usage.data.as_mut().unwrap();
        data["five_hour"]["utilization"] = 100.into();
        fable_usage::scoped_limit(data)["percent"] = 40.into();
        assert_eq!(confirm_cache(&usage), Confirm::NotYet);
        usage.observed_at = Some(FAILED_AT);
        assert_eq!(confirm_cache(&usage), Confirm::Limit { weekly_until: None });
    }

    #[test]
    fn only_a_fresh_full_window_confirms_a_limit() {
        let confirm = |usage: &Usage, at| confirm_with_clock(usage, at, now);
        assert_eq!(
            confirm(&usage(full(), 2_000, false), 1_000),
            Confirm::Limit { weekly_until: None }
        );
        // A stale or older answer proves nothing yet.
        assert_eq!(confirm(&usage(full(), 2_000, true), 1_000), Confirm::NotYet);
        assert_eq!(
            confirm(&usage(room(10.0, 10.0), 500, false), 1_000),
            Confirm::NotYet
        );
        let failed = Usage {
            data: None,
            observed_at: None,
            next_retry_at: 0,
            stale: true,
            error: Some("usage_unavailable".into()),
        };
        assert_eq!(confirm(&failed, 1_000), Confirm::NotYet);
        // Observed after the failure with room left: a short throttle.
        assert_eq!(
            confirm(&usage(room(10.0, 10.0), 2_000, false), 1_000),
            Confirm::Throttle
        );
        // A full Fable window is a limit too.
        let fable = json!({"five_hour": {"utilization": 1.0}, "seven_day": {"utilization": 1.0},
            "limits": [{"kind": "weekly_scoped", "percent": 100,
                "scope": {"model": {"id": null, "display_name": "Fable"}, "surface": null}}]});
        assert_eq!(
            confirm(&usage(fable, 2_000, false), 1_000),
            Confirm::Limit { weekly_until: None }
        );
        // A fresh full week confirms an ordinary limit. The next poll by
        // itself is insufficient evidence to skip the restart waits.
        let mut week = usage(room(3.0, 100.0), 2_000, false);
        week.next_retry_at = 4_000;
        assert_eq!(
            confirm_with_clock(&week, 2_000, || 3_000),
            Confirm::Limit { weekly_until: None }
        );
    }

    #[test]
    fn the_next_account_is_ready_unbilled_untried_and_not_crowded() {
        let rows = vec![
            row("cur", full()),
            row("low", room(85.0, 10.0)),
            row("tried", room(1.0, 1.0)),
            row(
                "billed",
                json!({"five_hour": {"utilization": 1.0},
                "seven_day": {"utilization": 1.0}}),
            ),
            row("busy", room(40.0, 40.0)),
            row("free", room(20.0, 20.0)),
        ];
        let none = HashMap::new();
        let tried = vec!["tried".to_string()];
        let take = |_: &str| Some(());
        assert_eq!(
            choose_and_take(&rows, "cur", &tried, &none, &[], take),
            Reserved::Taken("free".into(), ())
        );
        // A recent failover target is skipped (stagger), then the next best is used.
        let recent = [Record {
            at: now(),
            from: "x".into(),
            to: "free".into(),
            session_id: "s".into(),
        }];
        assert_eq!(
            choose_and_take(&rows, "cur", &tried, &none, &recent, take),
            Reserved::Taken("busy".into(), ())
        );
        // The 50% cap: 4 live sessions, 2 already on `free`: a third would hold 3 of 4.
        let live = HashMap::from([("free".to_string(), 2), ("cur".to_string(), 2)]);
        assert_eq!(
            choose_and_take(&rows, "cur", &tried, &live, &[], take),
            Reserved::Taken("busy".into(), ())
        );
        // Nothing left: no switch.
        let only = vec![row("cur", full()), row("low", room(85.0, 1.0))];
        assert_eq!(
            choose_and_take(&only, "cur", &[], &none, &[], take),
            Reserved::NoRoom("low: low (5h)".into())
        );
    }

    #[test]
    fn recovery_prefers_the_ready_account_whose_week_resets_first() {
        let with_reset = |week, reset: &str| {
            let mut data = room(25.0, week);
            data["seven_day"]["resets_at"] = json!(reset);
            data
        };
        let rows = [
            row("current", full()),
            row("amir5", with_reset(35.0, "2099-01-07T00:00:00Z")),
            row("amir", with_reset(62.0, "2099-01-02T00:00:00Z")),
        ];
        assert_eq!(
            choose_and_take(&rows, "current", &[], &HashMap::new(), &[], |_| Some(())),
            Reserved::Taken("amir".into(), ())
        );
    }

    #[test]
    fn a_recent_ready_account_can_take_the_same_failure_once_the_stagger_expires() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().into());
        let mut low = room(20.0, 85.0);
        low["seven_day"]["resets_at"] = json!("2099-01-02T00:00:00Z");
        let mut ready = room(20.0, 50.0);
        ready["seven_day"]["resets_at"] = json!("2099-01-07T00:00:00Z");
        let rows = [
            row("current", room(20.0, 100.0)),
            row("early", low),
            row("later", ready),
        ];
        let previous = Record {
            at: now(),
            from: "other".into(),
            to: "LATER".into(),
            session_id: "previous".into(),
        };
        record(&paths, &previous).unwrap();
        let attempt = |take: fn(&str) -> Option<()>| {
            reserve(
                &paths,
                &rows,
                "current",
                &[],
                (home.path(), "waiting"),
                now,
                take,
            )
            .unwrap()
        };
        let waiting = attempt(|_| panic!("no target should be taken during stagger"));
        assert_eq!(waiting, Reserved::StaggeredUntil(previous.at + STAGGER_MS));
        assert_eq!(
            recent(&paths, now(), STAGGER_MS),
            std::slice::from_ref(&previous)
        );
        // Age the existing fixture record, leaving the same failure and account set.
        let expired = Record {
            at: now() - STAGGER_MS,
            ..previous
        };
        std::fs::write(records_path(&paths), format!("{}\n", json!(expired))).unwrap();
        assert_eq!(attempt(|_| Some(())), Reserved::Taken("later".into(), ()));
        assert_eq!(recent(&paths, now(), STAGGER_MS).len(), 1);
    }

    #[test]
    fn no_room_reports_one_reason_for_each_other_account() {
        let mut stale = row("old", room(10.0, 10.0));
        stale.usage.as_mut().unwrap().stale = true;
        let mut unavailable = row("offline", room(10.0, 10.0));
        unavailable.available = false;
        let mut errored = row("failed", room(10.0, 10.0));
        errored.usage.as_mut().unwrap().error = Some("private provider detail".into());
        let mut billed = room(10.0, 10.0);
        billed["extra_usage"]["is_enabled"] = true.into();
        let mut scoped = room(10.0, 10.0);
        scoped["seven_day_opus"] = json!({"utilization": 100});
        let rows = [
            row("CURRENT", full()),
            row("low", room(5.0, 85.0)),
            row("weekly", room(5.0, 100.0)),
            row("short", full()),
            row("scoped", scoped),
            row("metered", billed),
            row("unknown", json!({"seven_day": {"utilization": 5}})),
            stale,
            unavailable,
            errored,
            ServerRow {
                alias: "unread".into(),
                available: true,
                usage: Err("private transport detail".into()),
            },
            row("missing", json!({"extra_usage": {"is_enabled": false}})),
            row("used", room(5.0, 5.0)),
            row("busy", room(5.0, 5.0)),
        ];
        let live = HashMap::from([("BUSY".into(), 1), ("current".into(), 1)]);
        // A staggered Low account will still be Low when its timer elapses.
        let recent = [Record {
            at: now(),
            from: "current".into(),
            to: "low".into(),
            session_id: "s".into(),
        }];
        let take = |_: &str| -> Option<()> { panic!("no target has room") };
        assert_eq!(
            choose_and_take(&rows, "current", &["USED".into()], &live, &recent, take),
            Reserved::NoRoom(concat!(
                "low: low (week); weekly: week limit; short: 5h limit; scoped: Opus limit; ",
                "metered: extra usage enabled; unknown: extra usage unknown; old: stale usage; ",
                "offline: unavailable; failed: usage unavailable; unread: usage unavailable; ",
                "missing: 5h or weekly usage missing; used: already tried; busy: crowded (2/3 live sessions)"
            ).into())
        );
        assert_eq!(
            choose_and_take(&rows[..1], "current", &[], &live, &[], take),
            Reserved::NoRoom("no other server accounts".into())
        );
    }

    #[test]
    fn a_single_session_is_never_blocked_by_the_cap() {
        let rows = vec![row("cur", full()), row("free", room(1.0, 1.0))];
        let live = HashMap::from([("cur".to_string(), 1)]);
        assert_eq!(
            choose_and_take(&rows, "cur", &[], &live, &[], |_| Some(())),
            Reserved::Taken("free".into(), ())
        );
    }

    #[test]
    fn switch_records_round_trip_and_age_out() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().to_path_buf());
        assert!(recent(&paths, now(), STAGGER_MS).is_empty());
        let old = Record {
            at: now() - 2 * STAGGER_MS,
            from: "a".into(),
            to: "b".into(),
            session_id: "s-1".into(),
        };
        let new = Record {
            at: now(),
            to: "c".into(),
            ..old.clone()
        };
        record(&paths, &old).unwrap();
        record(&paths, &new).unwrap();
        let future = Record {
            at: i64::MAX,
            ..new.clone()
        };
        record(&paths, &future).unwrap();
        // A small backwards wall-clock step does not release a just-reserved target.
        assert_eq!(
            recent(&paths, new.at - 1_000, STAGGER_MS),
            std::slice::from_ref(&new)
        );
        assert_eq!(recent(&paths, now(), STAGGER_MS), vec![new]);
        assert_eq!(recent(&paths, now(), 3 * STAGGER_MS).len(), 2);
    }

    #[test]
    fn live_sessions_count_held_leases_only() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().to_path_buf());
        let sessions = root(&paths).join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let session = |name: &str, alias: &str, held: bool| {
            let dir = sessions.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("session.json"),
                json!({"alias": alias}).to_string(),
            )
            .unwrap();
            let lock = File::create(dir.join("owner.lock")).unwrap();
            if held {
                lock.try_lock().unwrap();
            }
            (dir, lock)
        };
        let (own, _a) = session("run-own", "cur", true);
        let (_, _b) = session("run-b", "free", true);
        let (_, _c) = session("run-c", "free", true);
        let (_, _d) = session("run-d", "free", false);
        let (_, _e) = session("run-e", "cur", true);
        let live = live_sessions(&paths, &own);
        assert_eq!(live.get("free"), Some(&2));
        assert_eq!(live.get("cur"), Some(&1));
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn launches_without_a_prompt_keep_the_existing_recovery_note_policy() {
        let resumed = |args: &[&str]| resume_args(&os(args), "S").unwrap();
        // Every argument is a flag or a known flag's value: the prompt continues the turn.
        assert_eq!(
            resumed(&["--model", "opus", "--dangerously-skip-permissions"]),
            os(&[
                "--model",
                "opus",
                "--dangerously-skip-permissions",
                "--resume",
                "S",
                RECOVERY_PROMPT
            ])
        );
        assert_eq!(
            resumed(&["--effort=high", "--resume", "old"]),
            os(&["--effort=high", "--resume", "S", RECOVERY_PROMPT])
        );
        // One-value flags the CLI reference documents but `--help` does not list.
        for flag in ["--system-prompt-file", "--append-system-prompt-file"] {
            assert_eq!(
                resumed(&[flag, "prompt.txt"]),
                os(&[flag, "prompt.txt", "--resume", "S", RECOVERY_PROMPT]),
                "{flag}"
            );
        }
        // Do not add an optional recovery prompt for loose values of optional/variadic flags.
        for args in [
            &["--add-dir", "../lib", "../shared"][..],
            &["--allowedTools", "Bash", "Read"],
            &["--debug", "hooks"],
        ] {
            let mut expected = os(args);
            expected.extend(os(&["--resume", "S"]));
            assert_eq!(resumed(args), expected, "{args:?}");
        }
        assert!(resume_args(&os(&["-p", "hi"]), "S").is_err());
    }

    #[test]
    fn a_resume_discards_the_launch_prompt_but_keeps_option_values() {
        for (given, kept) in [
            (&["first request"][..], &[][..]),
            (&["-"], &[]),
            (&["--verbose", "first request"], &["--verbose"]),
            (
                &["first request", "--add-dir=../lib", "../shared"],
                &["--add-dir=../lib", "../shared"],
            ),
            (
                &["--allowed-tools", "Read", "--", "--print"],
                &["--allowed-tools", "Read"],
            ),
            (
                &["--add-dir", "../lib", "--resume", "old", "first request"],
                &["--add-dir", "../lib"],
            ),
            (
                &["--system-prompt", "--continue", "first request"],
                &["--system-prompt", "--continue"],
            ),
            (
                &[
                    "--permission-prompt-tool",
                    "mcp__test__permit",
                    "first request",
                ],
                &["--permission-prompt-tool", "mcp__test__permit"],
            ),
        ] {
            let mut expected = os(kept);
            expected.extend(os(&["--resume", "S"]));
            assert_eq!(resume_args(&os(given), "S").unwrap(), expected, "{given:?}");
            assert_eq!(
                prompted_resume(&os(given), "S", "renewal note").unwrap(),
                expected,
                "{given:?}"
            );
        }
    }

    #[test]
    fn the_confirm_window_starts_when_claude_is_first_idle_enough() {
        let mut deadline = Deadline::default();
        // The gate first opens 6.5 min after the failure (the user typed): not expired.
        assert!(!deadline.expired(0, 390_000));
        assert!(!deadline.expired(0, 390_000 + CONFIRM_FOR_MS - 1));
        assert!(deadline.expired(0, 390_000 + CONFIRM_FOR_MS + 1));
        // A new failure starts a new window.
        assert!(!deadline.expired(500_000, 800_000));
    }

    #[test]
    fn stagger_after_a_late_confirmation_allows_a_bounded_fresh_read() {
        let mut deadline = Deadline::default();
        let failure = 1;
        assert!(!deadline.expired(failure, 0));
        assert!(!deadline.expired(failure, CONFIRM_FOR_MS - 1));
        let until = CONFIRM_FOR_MS - 1 + STAGGER_MS;
        deadline.wait_until(until);
        assert!(deadline.waiting(failure, until - 1));
        assert!(!deadline.waiting(failure + 1, until - 1));
        assert!(!deadline.waiting(failure, until));
        assert!(!deadline.expired(failure, until));
        assert!(deadline.expired(failure, until + CONFIRM_FOR_MS + 1));
    }

    #[test]
    fn sessions_that_hit_the_limit_together_choose_different_accounts() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(home.path().to_path_buf());
        let rows = vec![
            row("cur", full()),
            row("a", room(10.0, 10.0)),
            row("b", room(20.0, 20.0)),
        ];
        let own = home.path().join("none");
        let take = |_: &str| Some(());
        let first = reserve(&paths, &rows, "cur", &[], (&own, "s-1"), now, take).unwrap();
        let second = reserve(&paths, &rows, "cur", &[], (&own, "s-2"), now, take).unwrap();
        assert_eq!(first, Reserved::Taken("a".into(), ()));
        assert_eq!(second, Reserved::Taken("b".into(), ()));
        let records = recent(&paths, now(), STAGGER_MS);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].session_id, "s-1");
        // Both targets are staggered. Neither a wait nor a failed take writes a record.
        assert_eq!(
            reserve(&paths, &rows, "cur", &[], (&own, "s-3"), now, take).unwrap(),
            Reserved::StaggeredUntil(records[0].at + STAGGER_MS)
        );
        let rows = vec![row("cur", full()), row("c", room(1.0, 1.0))];
        let failed = reserve(
            &paths,
            &rows,
            "cur",
            &[],
            (&own, "s-4"),
            now,
            |_| None::<()>,
        )
        .unwrap();
        assert_eq!(failed, Reserved::NotTaken);
        assert_eq!(recent(&paths, now(), STAGGER_MS).len(), 2);
    }
}

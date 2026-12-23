//! `server run` follows a replacement when the held grant is rejected or near expiry.
//! A different token revision alone does not restart a healthy Claude session.
use std::ffi::{OsStr, OsString};

use super::atomic_in_existing_dir;

/// Idle time after the last turn before a restart (ms).
pub(super) const IDLE_AFTER_STOP_MS: i64 = 600_000;
/// No terminal input for this long before a restart (ms): protects a draft being typed.
pub(super) const TTY_IDLE_MS: i64 = 600_000;
/// Ordinary renewal becomes eligible this long before the held grant expires.
pub(super) const EXPIRY_MARGIN_MS: i64 = 300_000;
/// The first prompt of a renewal resume only (never a first launch, a manual resume or a
/// failover). Claude Code can keep session cron jobs listed after a resume but stop firing
/// them (SAW-12610, 10-09): the session creates them again, catches up each missed job once,
/// then stops. Best effort: every listed job is reset and claudectl does not verify the tool
/// calls (docs/account-server.md).
pub(super) const CRON_NOTE: &str = "claudectl restarted this session on a renewed server \
token. Claude Code can keep session cron jobs listed after a resume but stop firing them. Run \
CronList. If it lists jobs, delete each one with CronDelete and create it again with CronCreate, \
with the same schedule and the same prompt. After re-creating the jobs, compare each job's \
schedule with the time since this session's last turn. If one or more fires were missed for a \
job, run that job's prompt ONCE now, regardless of how many fires were missed. Then stop: do \
no other work.";
/// At most this many restarts in one hour.
pub(super) const RESTARTS_PER_HOUR: usize = 3;

/// The monitor's clock. Debug builds honor `CLAUDECTL_TEST_RENEW_FAST=1` so the integration
/// test does not wait minutes; release builds always use the real values.
pub(super) struct Timing {
    pub tick_ms: u64,
    pub idle_after_ms: i64,
    pub tty_idle_ms: i64,
    pub hooks_wait_ms: i64,
    pub poll_far_ms: i64,
    pub poll_near_ms: i64,
    /// Wait after a failed token request.
    pub retry_ms: i64,
}
pub(super) fn timing() -> Timing {
    let fast =
        cfg!(debug_assertions) && std::env::var("CLAUDECTL_TEST_RENEW_FAST").as_deref() == Ok("1");
    if fast {
        Timing {
            tick_ms: 100,
            idle_after_ms: 300,
            tty_idle_ms: 0,
            hooks_wait_ms: 5_000,
            poll_far_ms: 0,
            poll_near_ms: 0,
            retry_ms: 0,
        }
    } else {
        Timing {
            tick_ms: 5_000,
            idle_after_ms: IDLE_AFTER_STOP_MS,
            tty_idle_ms: TTY_IDLE_MS,
            hooks_wait_ms: 30_000,
            poll_far_ms: 1_800_000,
            poll_near_ms: 300_000,
            retry_ms: 30_000,
        }
    }
}

/// A user or unknown exit takes precedence over a hook from our own shutdown.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum SessionEnd {
    OwnedShutdown,
    Stop,
}

impl SessionEnd {
    fn session_id(record: &serde_json::Value) -> Option<&str> {
        record["session_id"].as_str().filter(|id| !id.is_empty())
    }

    fn from_record(value: &serde_json::Value) -> Self {
        if value["owned_shutdown"].as_bool() == Some(true) {
            Self::OwnedShutdown
        } else {
            Self::Stop
        }
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Event {
    SessionStart(String),
    /// A hook event of another session than the last one seen: Claude continues under this
    /// ID (a fork, or a resume under a new ID) without a SessionStart for it (SAW-12882).
    Session(String),
    Prompt,
    Stop,
    /// A failed turn ended without proving that authentication recovered.
    Failed,
    IdlePrompt,
    /// A turn failed with `rate_limit` in this session; it also ended the turn.
    Limited(String),
    /// A turn failed with `authentication_failed`: the held token is dead; it also ended the
    /// turn.
    AuthFailed,
    /// Claude ended the session (/exit, /clear, logout): it is shutting down unless a new
    /// session starts. It names the session that ended, when Claude gave one.
    SessionEnd(Option<String>, SessionEnd),
}

/// One event per line: `{"at": <ms>, "event": "<hook event>", "session_id": "..",
/// "notification_type": ".."}`. Unknown or damaged lines are skipped. A known event other than
/// SessionEnd whose session differs from the last one seen in `text` is preceded by
/// `Event::Session`.
pub(super) fn parse_events(text: &str) -> Vec<(i64, Event)> {
    let mut last: Option<String> = None;
    let mut out = Vec::new();
    for (at, event, session) in text
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|v| {
            let at = v["at"].as_i64()?;
            let session = v["session_id"].as_str().map(str::to_owned);
            let event = match v["event"].as_str()? {
                "SessionStart" => Event::SessionStart(v["session_id"].as_str()?.to_string()),
                "UserPromptSubmit" => Event::Prompt,
                // A turn that failed with a usage limit can move the session to another
                // account (SAW-12693); it ended all the same.
                "StopFailure" if v["error"] == "rate_limit" => match v["session_id"].as_str() {
                    Some(session) => Event::Limited(session.to_string()),
                    None => Event::Failed,
                },
                "StopFailure" if v["error"] == "authentication_failed" => Event::AuthFailed,
                // A turn that failed (another API error) ends with
                // StopFailure: it ended all the same.
                "StopFailure" => Event::Failed,
                "Stop" => Event::Stop,
                "Notification" if v["notification_type"] == "idle_prompt" => Event::IdlePrompt,
                "SessionEnd" => Event::SessionEnd(
                    SessionEnd::session_id(&v).map(str::to_owned),
                    SessionEnd::from_record(&v),
                ),
                _ => return None,
            };
            Some((at, event, session))
        })
    {
        // A SessionEnd names the session that ended: it can arrive after the next one started
        // (/clear), so it never moves the current session.
        if let Some(session) = session
            && !matches!(event, Event::SessionEnd(..))
            && last.as_deref() != Some(session.as_str())
        {
            if !matches!(event, Event::SessionStart(_)) {
                out.push((at, Event::Session(session.clone())));
            }
            last = Some(session);
        }
        out.push((at, event));
    }
    out
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Idle {
    /// The current session: the latest SessionStart, or a later hook event of another
    /// session (a fork).
    pub session: Option<String>,
    /// Hook time of the transition into this conversation.
    pub session_since: Option<i64>,
    /// Since when Claude waits for input; None while a turn runs.
    pub since: Option<i64>,
    /// The session and time of the latest turn that failed with `rate_limit`, until the
    /// next prompt or session.
    pub limited: Option<(String, i64)>,
    /// Why the current conversation ended, until the next session starts.
    pub ended: Option<(SessionEnd, i64)>,
    /// A missing or damaged record can hide a conversation switch. A later empty
    /// read cannot restore it. Only exits folded from intact history are known.
    pub incomplete_history: bool,
    pub verified_ends: std::collections::HashSet<(i64, String)>,
    /// The latest unresolved `authentication_failed`. A successful Stop clears it; a prompt,
    /// idle notification or other failure does not prove recovery. A different session starts clear.
    pub auth_failed: Option<i64>,
    /// Whether the authentication failure interrupted a running turn. A failure observed after
    /// a completed Stop is idle recovery and must resume without a continuation prompt.
    pub auth_failed_interrupted: Option<bool>,
    /// Count activity even when two turns end in the same millisecond.
    pub observed_events: u64,
}

impl Idle {
    /// Whether the latest turn ended on a usage limit or an authentication failure.
    pub(super) fn turn_failed(&self) -> bool {
        let limited = self.limited.as_ref();
        let limited = limited.filter(|(session, _)| Some(session) == self.session.as_ref());
        let limited = limited.map(|(_, at)| *at);
        self.since.is_some()
            && (self.since == limited
                || (self.since == self.auth_failed && self.auth_failed_interrupted != Some(false)))
    }
    fn exit_applies(&self, id: Option<&str>, at: Option<i64>) -> bool {
        self.session.is_none()
            || id.is_none_or(|id| {
                Some(id) == self.session.as_deref()
                    || self.incomplete_history
                        && !at.is_some_and(|at| self.verified_ends.contains(&(at, id.to_owned())))
            })
    }
}

#[cfg(test)]
pub(super) fn idle_state(events: &[(i64, Event)]) -> Idle {
    let mut idle = Idle::default();
    fold(&mut idle, events);
    idle
}

/// Apply newly read events to the idle state (the monitor reads the log incrementally).
pub(super) fn fold(idle: &mut Idle, events: &[(i64, Event)]) {
    let mut source = None;
    for (at, event) in events {
        // Session is a synthetic parser transition, not another hook record.
        let repeated_idle = matches!(event, Event::IdlePrompt)
            && idle.since.is_some()
            && idle.auth_failed_interrupted == Some(false)
            && idle.auth_failed.is_none()
            && idle.limited.is_none();
        if !matches!(event, Event::Session(_)) && !repeated_idle {
            idle.observed_events = idle.observed_events.saturating_add(1);
        }
        if let Event::SessionStart(id) | Event::Session(id) = event {
            source = Some(id.as_str());
        }
        // Apply the source to each record. A delayed hook and a later real fork
        // can have the same ID and arrive together in one read.
        if let Some(id) = source
            && !matches!(event, Event::SessionEnd(..))
        {
            if idle.session_since.is_some_and(|since| *at < since) {
                continue;
            }
            let changed = idle.session.as_deref() != Some(id);
            if changed || matches!(event, Event::SessionStart(_)) {
                if idle
                    .ended
                    .is_some_and(|(intent, end)| intent == SessionEnd::Stop && *at <= end)
                {
                    continue;
                }
                if changed {
                    idle.auth_failed = None;
                    idle.auth_failed_interrupted = None;
                    idle.session = Some(id.to_owned());
                }
                idle.session_since = Some(*at);
                idle.ended = None;
            }
        }
        match event {
            Event::SessionStart(_) => {
                idle.since = Some(*at);
                idle.limited = None;
                idle.auth_failed_interrupted = None;
            }
            Event::Session(_) => {}
            // Only the end of the current session (or of an unnamed one) means Claude is
            // exiting: after /clear, the old session's end can arrive after the new start.
            Event::SessionEnd(ended, intent) => {
                if let Some(id) = ended {
                    if !idle.incomplete_history {
                        idle.verified_ends.insert((*at, id.clone()));
                    }
                    if idle.session_since.is_some_and(|since| *at < since) {
                        continue;
                    }
                }
                if idle.exit_applies(ended.as_deref(), Some(*at)) {
                    let (previous, time) = idle.ended.unwrap_or((*intent, *at));
                    idle.ended = Some((previous.max(*intent), time.max(*at)));
                }
            }
            Event::Prompt => {
                idle.since = None;
                idle.limited = None;
                idle.auth_failed_interrupted = None;
            }
            // A turn just ended: the idle time starts now.
            Event::Stop => {
                idle.since = Some(*at);
                idle.auth_failed = None;
                idle.auth_failed_interrupted = Some(false);
            }
            Event::Failed => idle.since = Some(*at),
            Event::IdlePrompt => {
                idle.since.get_or_insert(*at);
                if idle.auth_failed.is_none() {
                    idle.auth_failed_interrupted = Some(false);
                }
            }
            Event::Limited(session) => {
                idle.since = Some(*at);
                idle.limited = Some((session.clone(), *at));
            }
            Event::AuthFailed => {
                idle.auth_failed_interrupted = if idle.auth_failed_interrupted == Some(false) {
                    Some(false)
                } else {
                    idle.since.is_none().then_some(true)
                };
                idle.since = Some(*at);
                idle.auth_failed = Some(*at);
            }
        }
    }
}

/// A bound launch UUID makes a failed renewal resume terminal. Names and fork sources do not.
pub(super) fn launch_session(args: &[OsString]) -> Option<&str> {
    let mut resume = None;
    let mut session = None;
    let mut fork = false;
    let mut rest = args.iter().peekable();
    while let Some(arg) = rest.next() {
        let Some(arg) = arg.to_str() else {
            continue;
        };
        if arg == "--" {
            break;
        }
        if super::failover::takes_one_value(arg) {
            rest.next();
            continue;
        }
        if arg == "--fork-session" {
            fork = true;
            continue;
        }
        let (flag, assigned) = arg
            .split_once('=')
            .map_or((arg, None), |(flag, value)| (flag, Some(value)));
        if !matches!(flag, "--resume" | "-r" | "--session-id") {
            continue;
        }
        let value = assigned
            .or_else(|| {
                rest.next_if(|value| !looks_like_option(value))
                    .and_then(|value| value.to_str())
            })
            .filter(|value| is_session_uuid(value));
        if flag == "--session-id" {
            session = value;
        } else {
            resume = value;
        }
    }
    session.or(resume.filter(|_| !fork))
}

/// Preserve conversation identity when a failed resume cannot safely start fresh.
#[cfg(unix)]
pub(super) fn failed_resume_stops(args: &[OsString], cause: super::restart_gate::Cause) -> bool {
    use super::restart_gate::Cause;
    cause == Cause::AuthRecovery || (cause == Cause::Renewal && launch_session(args).is_some())
}

fn is_session_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

/// Only an actual print flag marks a one-shot run, not an option value or literal prompt.
pub(super) fn is_one_shot(args: &[OsString]) -> bool {
    let mut rest = args.iter().peekable();
    while let Some(arg) = rest.next() {
        let text = arg.to_string_lossy();
        if text == "--" {
            break;
        }
        if super::failover::takes_one_value(&text) {
            rest.next();
        } else if omit_session_arg(&text, &mut rest).is_err() {
            return true;
        }
    }
    false
}

/// Consume session selectors as they appear, before removing them can change option grouping.
pub(super) fn omit_session_arg(
    arg: &str,
    rest: &mut std::iter::Peekable<std::slice::Iter<'_, OsString>>,
) -> anyhow::Result<bool> {
    let (flag, assigned) = arg
        .split_once('=')
        .map_or((arg, false), |(flag, _)| (flag, true));
    match flag {
        "-p" | "--print" => anyhow::bail!("cannot restart a one-shot run"),
        "--session-id" => {
            if !assigned {
                rest.next();
            }
        }
        "--resume" | "-r" => {
            if !assigned {
                rest.next_if(|next| !looks_like_option(next));
            }
        }
        "-c" | "--continue" | "--fork-session" if !assigned => {}
        _ => return Ok(false),
    }
    Ok(true)
}

/// The hook location belongs to the active conversation; never retain its contents.
pub(super) fn record_model_transcript(
    directory: &std::path::Path,
    event: &serde_json::Value,
) -> anyhow::Result<()> {
    // /clear can deliver an old SessionEnd after the new SessionStart.
    if event["hook_event_name"] == "SessionEnd" {
        return Ok(());
    }
    if let (Some(path), Some(session)) = (
        event["transcript_path"].as_str(),
        event["session_id"].as_str(),
    ) {
        let file = directory.join("model-transcript.json");
        let location = serde_json::json!({"path":path,"session_id":session});
        let previous = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        if previous.as_ref() != Some(&location) {
            atomic_in_existing_dir(&file, &location)?;
        }
    }
    Ok(())
}

pub(super) fn live_model(directory: &std::path::Path, session: &str) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let location: serde_json::Value =
        serde_json::from_slice(&std::fs::read(directory.join("model-transcript.json")).ok()?)
            .ok()?;
    if location["session_id"] != session {
        return None;
    }
    let mut file = std::fs::File::open(location["path"].as_str()?).ok()?;
    let info = file.metadata().ok()?;
    if !info.is_file() {
        return None;
    }
    let mut end = info.len();
    let mut offset = end;
    let mut block = [0u8; 64 * 1024];
    // Scan backwards and stop at the newest main-conversation assistant model.
    // Only byte offsets span blocks; a large transcript row is never buffered whole.
    while offset > 0 {
        let size = offset.min(block.len() as u64) as usize;
        offset -= size as u64;
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut block[..size]).ok()?;
        for index in (0..size).rev() {
            if block[index] == b'\n' {
                let start = offset + index as u64 + 1;
                if let Some(model) = transcript_model(&mut file, start, end) {
                    return Some(model);
                }
                end = start - 1;
            }
        }
    }
    transcript_model(&mut file, 0, end)
}

/// Incrementally read scheduler metadata without retaining prompts or tool output.
#[cfg(unix)]
#[derive(Default)]
pub(super) struct CronActivity {
    source: Option<(String, std::path::PathBuf, u64)>,
    offset: u64,
    last: Option<i64>,
}

#[cfg(unix)]
impl CronActivity {
    pub(super) fn last_fire(&mut self, directory: &std::path::Path, session: &str) -> Option<i64> {
        self.read_fire(directory, session).or_else(|| {
            self.source
                .as_ref()
                .filter(|(previous, _, _)| previous == session)
                .and(self.last)
        })
    }

    fn read_fire(&mut self, directory: &std::path::Path, session: &str) -> Option<i64> {
        use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
        use std::os::unix::fs::MetadataExt;
        #[derive(serde::Deserialize)]
        struct Entry {
            #[serde(rename = "type")]
            kind: Option<String>,
            #[serde(rename = "sessionId")]
            session: Option<String>,
            #[serde(default, rename = "isSidechain")]
            sidechain: bool,
            #[serde(rename = "wakeupSource")]
            wakeup: Option<String>,
            #[serde(rename = "turnOrigin")]
            origin: Option<String>,
            timestamp: Option<String>,
        }
        let location: serde_json::Value =
            serde_json::from_slice(&std::fs::read(directory.join("model-transcript.json")).ok()?)
                .ok()?;
        if location["session_id"] != session {
            return None;
        }
        let path = std::path::PathBuf::from(location["path"].as_str()?);
        let mut file = std::fs::File::open(&path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        let source = (session.to_owned(), path, metadata.ino());
        if self.source.as_ref() != Some(&source) || metadata.len() < self.offset {
            if self
                .source
                .as_ref()
                .is_none_or(|(previous, _, _)| previous != session)
            {
                self.last = None;
            }
            self.source = Some(source);
            self.offset = 0;
        }
        file.seek(SeekFrom::Start(self.offset)).ok()?;
        let mut reader = BufReader::new(file.take(metadata.len() - self.offset));
        let mut row = Vec::new();
        loop {
            row.clear();
            let bytes = (&mut reader)
                .take((HOOK_INPUT_LIMIT + 1) as u64)
                .read_until(b'\n', &mut row)
                .ok()?;
            if bytes == 0 {
                break;
            }
            if row.last() != Some(&b'\n') {
                // Stream past oversized rows without allocating their prompt/output.
                let mut skipped = bytes as u64;
                while row.last() != Some(&b'\n') {
                    row.clear();
                    let bytes = (&mut reader)
                        .take((HOOK_INPUT_LIMIT + 1) as u64)
                        .read_until(b'\n', &mut row)
                        .ok()?;
                    skipped += bytes as u64;
                    if bytes == 0 {
                        return self.last;
                    }
                }
                self.offset += skipped;
                continue;
            }
            self.offset += bytes as u64;
            let Ok(entry) = serde_json::from_slice::<Entry>(&row) else {
                continue;
            };
            if entry.kind.as_deref() == Some("user")
                && !entry.sidechain
                && entry.session.as_deref() == Some(session)
                && (matches!(
                    entry.wakeup.as_deref(),
                    Some("schedule_wakeup" | "loop_wakeup")
                ) || entry.origin.as_deref() == Some("scheduled"))
                && let Some(at) = entry
                    .timestamp
                    .as_deref()
                    .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            {
                self.last = Some(self.last.unwrap_or(i64::MIN).max(at.timestamp_millis()));
            }
        }
        self.last
    }
}

fn transcript_model(file: &mut std::fs::File, start: u64, end: u64) -> Option<String> {
    use std::io::{BufReader, Read, Seek, SeekFrom};
    #[derive(serde::Deserialize)]
    struct Message {
        model: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        #[serde(rename = "type")]
        kind: Option<String>,
        #[serde(default, rename = "isSidechain")]
        sidechain: bool,
        message: Option<Message>,
    }
    if start >= end {
        return None;
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    // Deserialization ignores message contents rather than allocating a JSON value for them.
    let entry: Entry = serde_json::from_reader(BufReader::new(file.take(end - start))).ok()?;
    if entry.kind.as_deref() != Some("assistant") || entry.sidechain {
        return None;
    }
    entry
        .message?
        .model
        .filter(|model| !model.trim().is_empty() && model != "<synthetic>")
}

/// Replace launch model flags only when the conversation provides a live model.
/// Otherwise the original launch model remains this session's saved default.
pub(super) fn keep_live_model(args: &mut Vec<OsString>, model: Option<&str>) {
    let Some(model) = model else { return };
    let mut out = vec!["--model".into(), model.into()];
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let text = arg.to_string_lossy();
        if text == "--" {
            out.push(arg.clone());
            out.extend(rest.cloned());
            break;
        }
        if text == "--model" {
            rest.next();
        } else if !text.starts_with("--model=") {
            out.push(arg.clone());
            if super::failover::takes_one_value(&text) {
                out.extend(rest.next().cloned());
            }
        }
    }
    *args = out;
}

pub(super) fn looks_like_option(arg: &OsStr) -> bool {
    let bytes = arg.as_encoded_bytes();
    bytes.len() > 1 && bytes[0] == b'-'
}

pub(super) struct Inputs<'a> {
    pub now: i64,
    pub held_revision: &'a str,
    pub held_expires_at: i64,
    pub server_revision: &'a str,
    pub server_expires_at: i64,
    pub idle: &'a Idle,
    pub idle_after_ms: i64,
    /// Required time without terminal input.
    pub tty_gate_ms: i64,
    /// Time since the last terminal input; None without a terminal.
    pub tty_idle_ms: Option<i64>,
    pub restarts_last_hour: usize,
}

#[derive(Debug, PartialEq)]
pub(super) enum Decision {
    Keep,
    /// The held token is dead but Claude is busy: try again later.
    Wait(&'static str),
    Restart,
}

pub(super) fn decide(i: &Inputs) -> Decision {
    if i.server_revision == i.held_revision || !restart_needed(i) {
        return Decision::Keep;
    }
    if !replacement_ready(i) {
        return Decision::Wait("the new token does not outlive the held one");
    }
    match idle_gate(i) {
        Ok(()) => Decision::Restart,
        Err(reason) => Decision::Wait(reason),
    }
}

pub(super) fn replacement_ready(i: &Inputs) -> bool {
    usable_successor(
        (i.held_revision, i.held_expires_at),
        (i.server_revision, i.server_expires_at),
        i.idle.auth_failed.is_some(),
        i.now,
    )
}

/// A rejected grant has no remaining usable lifetime, regardless of its recorded expiry.
pub(super) fn usable_successor(
    (held_revision, held_expiry): (&str, i64),
    (offered_revision, offered_expiry): (&str, i64),
    rejected: bool,
    now: i64,
) -> bool {
    held_revision != offered_revision
        && offered_expiry > now
        && (rejected || offered_expiry > held_expiry)
}

/// Normal renewals require idle admission. A dead token overrides workload delays and
/// the hourly budget, while preserving explicit session exit and session identity.
pub(super) fn idle_gate(i: &Inputs) -> Result<(), &'static str> {
    if i.idle.session.is_none() {
        return Err("no session id from Claude yet");
    }
    // A clean exit (/exit) ends `server run`; it is never turned into a resume (CX-0119).
    if i.idle.ended.is_some() {
        return Err("Claude is ending the session");
    }
    let recovering = held_token_dead(i);
    if recovering {
        return Ok(());
    }
    match i.idle.since {
        None => return Err("a turn is running"),
        Some(since) if !recovering && i.now - since < i.idle_after_ms => {
            return Err("the last turn ended less than 10 min ago");
        }
        Some(_) => {}
    }
    if !recovering && i.tty_idle_ms.is_some_and(|ms| ms < i.tty_gate_ms) {
        return Err("terminal input in the last 10 min");
    }
    // restart_gate separately protects task-output descendants and explicit holds.
    // MCP/LSP/caffeinate helpers without task output never block admission.
    if i.restarts_last_hour >= RESTARTS_PER_HOUR {
        return Err("restart budget used up for this hour");
    }
    Ok(())
}

/// Whether the held token can no longer work: it expired, or a turn failed with
/// `authentication_failed` (a forced rotation revokes it before expiry).
pub(super) fn held_token_dead(i: &Inputs) -> bool {
    i.now >= i.held_expires_at || i.idle.auth_failed.is_some()
}

/// A newer revision alone does not make the held grant unusable. Renew only for
/// an observed rejection or within five minutes of the held grant's expiry.
pub(super) fn restart_needed(i: &Inputs) -> bool {
    held_token_dead(i) || i.held_expires_at.saturating_sub(i.now) <= EXPIRY_MARGIN_MS
}

/// The error types of a failed turn in Claude Code's StopFailure hook (2.1.295).
const TURN_ERRORS: &[&str] = &[
    "authentication_failed",
    "oauth_org_not_allowed",
    "account_on_hold",
    "verification_required",
    "billing_error",
    "rate_limit",
    "overloaded",
    "invalid_request",
    "model_not_found",
    "server_error",
    "unknown",
    "max_output_tokens",
    "cloud_credential_error",
];

/// The most hook input read; a longer input counts as a failed event.
pub(super) const HOOK_INPUT_LIMIT: usize = 1 << 20;

/// The session directory, only when it is a `run-*` directory directly under `sessions`.
fn session_dir(
    sessions: &std::path::Path,
    dir: &std::path::Path,
) -> anyhow::Result<std::path::PathBuf> {
    let sessions = sessions.canonicalize()?;
    let dir = dir.canonicalize()?;
    let is_session = dir.parent() == Some(sessions.as_path())
        && dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("run-"));
    if !is_session {
        anyhow::bail!("not a server session directory");
    }
    Ok(dir)
}

/// Tell the monitor its event log is incomplete: it then stops renewing this session.
fn mark_hook_error(dir: &std::path::Path) {
    let _ = std::fs::File::create(dir.join("hook-error"));
}

fn publish_hook_intent(dir: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    let pending = dir.join(format!("hook-pending.{}", std::process::id()));
    if let Err(error) =
        atomic_in_existing_dir(&pending, &serde_json::json!({"pid": std::process::id()}))
    {
        mark_hook_error(dir);
        let _ = std::fs::remove_file(&pending);
        return Err(error);
    }
    Ok(pending)
}

fn publish_session_end_intent(
    dir: &std::path::Path,
    at: i64,
    session: Option<&str>,
    reason: Option<&str>,
) -> anyhow::Result<SessionEnd> {
    (|| {
        let marker = dir.join(format!("session-end-intent.{}", std::process::id()));
        let mut record = serde_json::json!({"at": at, "session_id": session});
        // Even an input-blocked hook is a veto. Only promote the completed,
        // non-user shutdown after it has observed our signal under the same lock.
        atomic_in_existing_dir(&marker, &record)?;
        #[cfg(unix)]
        if reason == Some("other") {
            let order = super::restart_gate::signal_order(dir, true)?;
            if order.metadata()?.len() == 1 {
                record["owned_shutdown"] = true.into();
                atomic_in_existing_dir(&marker, &record)?;
                return Ok(SessionEnd::OwnedShutdown);
            }
        }
        #[cfg(not(unix))]
        let _ = reason;
        Ok(SessionEnd::Stop)
    })()
    .inspect_err(|_| {
        let _ = atomic_in_existing_dir(
            &dir.join("session-end-error"),
            &serde_json::json!({"at":at,"session_id":session}),
        );
        mark_hook_error(dir);
    })
}

/// Typed lifecycle intent survives blocked hook input, admission and post-exit drain.
pub(super) fn session_end_intent(
    dir: &std::path::Path,
    idle: &Idle,
) -> anyhow::Result<Option<SessionEnd>> {
    // With an incomplete workload log, a different ID could be a conversation
    // switch we missed. Ignore only exits we already folded for that other ID.
    match super::private_read(&dir.join("session-end-error")) {
        Ok(bytes) => {
            let failure: serde_json::Value = serde_json::from_slice(&bytes)?;
            if idle.exit_applies(SessionEnd::session_id(&failure), failure["at"].as_i64()) {
                anyhow::bail!("SessionEnd intent publication failed");
            }
        }
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {}
        Err(error) => return Err(error),
    }
    let mut ended = None;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with("session-end-intent.")
        {
            continue;
        }
        let bytes = match super::private_read(&entry.path()) {
            Ok(bytes) => bytes,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        let at = value["at"]
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("SessionEnd intent time unavailable"))?;
        if !idle.exit_applies(SessionEnd::session_id(&value), Some(at))
            || entry
                .file_name()
                .to_string_lossy()
                .starts_with("session-end-intent.done.")
                && idle.session_since.is_some_and(|since| at < since)
        {
            continue;
        }
        ended = ended.max(Some(SessionEnd::from_record(&value)));
    }
    if ended.is_none() {
        // A readable directory can still refuse native exit-intent publication.
        use std::io::Write;
        let mut probe = tempfile::Builder::new()
            .prefix("exit-intent-probe.")
            .tempfile_in(dir)?;
        probe.write_all(b"{}\n")?;
    }
    Ok(ended)
}

pub(super) fn clear_session_end_intents(dir: &std::path::Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    let order = super::restart_gate::signal_order(dir, false)?;
    #[cfg(unix)]
    order.set_len(0)?;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == "session-end-error"
            || entry
                .file_name()
                .to_string_lossy()
                .starts_with("session-end-intent.")
        {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// The `server hook` entry point: read the hook input (at most `HOOK_INPUT_LIMIT`) and
/// record it. Any read, size or parse failure leaves the error marker (fail closed).
pub(super) fn hook_from(
    sessions: &std::path::Path,
    dir: &std::path::Path,
    input: impl std::io::Read,
    now: i64,
    session_end: bool,
) -> anyhow::Result<()> {
    use std::io::Read;
    let dir = session_dir(sessions, dir)?;
    if session_end {
        publish_session_end_intent(&dir, now, None, None)?;
    }
    // Reading stdin may wait while the native client submits its hook payload.
    // Publish before that wait, as well as before either admission lock.
    let pending = publish_hook_intent(&dir)?;
    let mut text = String::new();
    let read = input
        .take(HOOK_INPUT_LIMIT as u64 + 1)
        .read_to_string(&mut text);
    if read.is_err() || text.len() > HOOK_INPUT_LIMIT {
        mark_hook_error(&dir);
        let _ = std::fs::remove_file(&pending);
        anyhow::bail!("hook input unreadable or too large");
    }
    record_hook(sessions, &dir, &text, now)
}

/// Append one hook event to `<session dir>/events`. Only the event name, session id,
/// notification type and time are kept; the hook input is never stored. The directory must
/// be a session directory under this machine's sessions root.
/// Hooks also keep the current transcript location privately for restart model selection.
/// Armed Operator cron recovery keeps its own Stop/idle location to verify the inventory.
pub(super) fn record_hook(
    sessions: &std::path::Path,
    dir: &std::path::Path,
    input: &str,
    now: i64,
) -> anyhow::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let dir = session_dir(sessions, dir)?;
    let pending = publish_hook_intent(&dir)?;
    let v: serde_json::Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(error) => {
            mark_hook_error(&dir);
            let _ = std::fs::remove_file(&pending);
            return Err(error.into());
        }
    };
    let end = if v["hook_event_name"] == "SessionEnd" {
        Some(publish_session_end_intent(
            &dir,
            now,
            v["session_id"].as_str(),
            v["reason"].as_str(),
        )?)
    } else {
        None
    };
    #[cfg(unix)]
    let _hook_admission = match super::restart_gate::hook_admission(&dir) {
        Ok(lock) => lock,
        Err(error) => {
            mark_hook_error(&dir);
            let _ = std::fs::remove_file(&pending);
            return Err(error);
        }
    };
    #[cfg(unix)]
    let _admission = match super::restart_gate::admission(&dir) {
        Ok(lock) => lock,
        Err(error) => {
            mark_hook_error(&dir);
            let _ = std::fs::remove_file(&pending);
            return Err(error);
        }
    };
    // The error type of a failed turn, only from Claude Code's known values; its details
    // and the last message are never kept.
    let error = (v["hook_event_name"] == "StopFailure").then(|| {
        let authentication_failed = v["error"] == "authentication_failed"
            || v["status_code"].as_u64() == Some(401)
            || ["error", "error_details"].iter().any(|field| {
                v[field].as_str().is_some_and(|text| {
                    let text = text.to_ascii_lowercase();
                    [
                        "oauth token revoked",
                        "oauth access token has expired",
                        "please run /login",
                    ]
                    .iter()
                    .any(|message| text.contains(message))
                })
            });
        let known = if authentication_failed {
            "authentication_failed"
        } else {
            v["error"]
                .as_str()
                .filter(|e| TURN_ERRORS.contains(e))
                .unwrap_or("unknown")
        };
        serde_json::Value::from(known)
    });
    let mut line = serde_json::json!({
        "at": now,
        "event": v["hook_event_name"],
        "session_id": v["session_id"],
        "notification_type": v["notification_type"],
        "error": error,
    });
    if let Some(end) = end {
        line["owned_shutdown"] = (end == SessionEnd::OwnedShutdown).into();
    }
    if let Err(error) = record_model_transcript(&dir, &v) {
        mark_hook_error(&dir);
        let _ = std::fs::remove_file(&pending);
        return Err(error);
    }
    #[cfg(unix)]
    if let Err(error) = super::crons::record_transcript(&dir, &v) {
        mark_hook_error(&dir);
        let _ = std::fs::remove_file(&pending);
        return Err(error);
    }
    let path = dir.join("events");
    let mut options = std::fs::OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let written = options.open(&path).and_then(|mut file| {
        if file.metadata()?.len() > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                file.write_all(b"\n")?;
            }
        }
        writeln!(file, "{line}")
    });
    if let Err(error) = written {
        mark_hook_error(&dir);
        let _ = std::fs::remove_file(&pending);
        return Err(error.into());
    }
    std::fs::remove_file(pending).ok();
    if let Some(end) = end {
        let pid = std::process::id();
        let marker = dir.join(format!("session-end-intent.{pid}"));
        if end == SessionEnd::Stop {
            // Keep completed exits independently of the workload log until the next
            // child starts. The timestamp scopes an exit across a later /resume.
            std::fs::rename(
                marker,
                dir.join(format!("session-end-intent.done.{pid}.{now}")),
            )?;
        } else {
            std::fs::remove_file(marker)?;
        }
    }
    #[cfg(unix)]
    {
        // Keep hook ordering while the nonblocking report runs outside the restart lock.
        drop(_admission);
        super::session::report_native_status(&v);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_the_latest_turn_counts_as_failed() {
        let failures: [fn() -> Event; 2] = [|| Event::Limited("s".into()), || Event::AuthFailed];
        for failure in failures {
            let failed_after = |next: Option<Event>| {
                let mut events = vec![(0, Event::SessionStart("s".into())), (1, failure())];
                events.extend(next.map(|event| (2, event)));
                idle_state(&events).turn_failed()
            };
            assert!(failed_after(None));
            assert!(failed_after(Some(Event::IdlePrompt)));
            assert!(!failed_after(Some(Event::Stop)));
            assert!(!failed_after(Some(Event::Session("fork".into()))));
        }
    }

    #[test]
    fn an_exit_survives_later_idle_notifications_for_the_same_conversation() {
        let mut idle = idle_state(&parse_events(
            r#"{"at":1,"event":"SessionStart","session_id":"s"}
{"at":2,"event":"SessionEnd","session_id":"s","owned_shutdown":false}"#,
        ));
        fold(
            &mut idle,
            &parse_events(
                r#"{"at":3,"event":"Notification","session_id":"s","notification_type":"idle_prompt"}"#,
            ),
        );
        assert_eq!(idle.ended.map(|(intent, _)| intent), Some(SessionEnd::Stop));
    }

    #[test]
    fn a_delayed_end_from_an_earlier_visit_to_the_same_conversation_is_stale() {
        let idle = idle_state(&parse_events(
            r#"{"at":1,"event":"SessionStart","session_id":"a"}
{"at":20,"event":"SessionStart","session_id":"b"}
{"at":30,"event":"SessionStart","session_id":"a"}
{"at":10,"event":"SessionEnd","session_id":"a","reason":"resume"}"#,
        ));
        assert_eq!(idle.session.as_deref(), Some("a"));
        assert_eq!(idle.ended, None);
    }

    #[test]
    fn a_delayed_event_from_an_old_session_cannot_supersede_a_user_exit() {
        let idle = idle_state(&parse_events(
            r#"{"at":20,"event":"SessionStart","session_id":"b"}
{"at":30,"event":"SessionEnd","session_id":"b"}
{"at":10,"event":"Notification","session_id":"a","notification_type":"idle_prompt"}"#,
        ));
        assert_eq!(idle.session.as_deref(), Some("b"));
        assert_eq!(idle.ended.map(|(intent, _)| intent), Some(SessionEnd::Stop));
        let mut one_batch = idle.clone();
        let mut incremental = idle;
        let delayed = r#"{"at":10,"event":"Stop","session_id":"a"}"#;
        let fork = r#"{"at":40,"event":"UserPromptSubmit","session_id":"a"}"#;
        fold(&mut one_batch, &parse_events(&format!("{delayed}\n{fork}")));
        fold(&mut incremental, &parse_events(delayed));
        fold(&mut incremental, &parse_events(fork));
        assert_eq!(one_batch, incremental);
        assert_eq!(one_batch.session.as_deref(), Some("a"));
    }

    #[test]
    fn an_ended_session_is_never_restarted_until_a_new_one_starts() {
        // /exit fires SessionEnd, then Claude shuts down: never a restart (CX-0119).
        let text = [
            r#"{"at":1,"event":"SessionStart","session_id":"s"}"#,
            r#"{"at":2,"event":"Stop","session_id":"s"}"#,
            r#"{"at":3,"event":"SessionEnd","session_id":"s","reason":"prompt_input_exit"}"#,
        ]
        .join("\n");
        let ended = idle_state(&parse_events(&text));
        assert_eq!(
            ended.ended.map(|(intent, _)| intent),
            Some(SessionEnd::Stop)
        );
        let mut i = inputs(&ended);
        i.now = 10_000_000;
        assert!(matches!(decide(&i), Decision::Wait(_)));
        // /clear ends the session and starts a new one: that one may follow a new token.
        let cleared = [
            (1, Event::SessionStart("s".into())),
            (3, Event::SessionEnd(Some("s".into()), SessionEnd::Stop)),
            (4, Event::SessionStart("t".into())),
        ];
        assert_eq!(idle_state(&cleared).ended, None);
    }

    use super::*;

    #[cfg(unix)]
    #[test]
    fn failed_resume_preserves_the_cause_and_bound_launch_safety_policy() {
        use super::super::restart_gate::Cause;
        const WRAPPER: &str = "ebeca78f-687a-4ad7-8f05-b988a6690cb5";
        const FORK: &str = "92f1f6f1-0000-4000-8000-000000000001";
        let assigned = format!("--resume={WRAPPER}");
        let session = format!("--session-id={WRAPPER}");
        // Expected order: authentication recovery, ordinary renewal, account failover.
        for (args, expected) in [
            (os(&["--resume", WRAPPER]), [true, true, false]),
            (os(&[&assigned]), [true, true, false]),
            (os(&["-r", WRAPPER]), [true, true, false]),
            (os(&["--session-id", WRAPPER]), [true, true, false]),
            (os(&[&session]), [true, true, false]),
            (
                os(&["--session-id", FORK, "--resume", WRAPPER, "--fork-session"]),
                [true, true, false],
            ),
            (os(&[]), [true, false, false]),
            (os(&["--resume", "search"]), [true, false, false]),
            (os(&["--continue"]), [true, false, false]),
            (
                os(&["--resume", WRAPPER, "--fork-session"]),
                [true, false, false],
            ),
            (os(&["--", "--resume", WRAPPER]), [true, false, false]),
        ] {
            for (cause, stop) in [Cause::AuthRecovery, Cause::Renewal, Cause::Failover]
                .into_iter()
                .zip(expected)
            {
                assert_eq!(
                    failed_resume_stops(&args, cause),
                    stop,
                    "{cause:?}: {args:?}"
                );
            }
        }
    }

    #[test]
    fn launch_identity_does_not_interpret_option_values_as_options() {
        const WRAPPER: &str = "ebeca78f-687a-4ad7-8f05-b988a6690cb5";
        const LIVE: &str = "31555be4-b5c0-4323-ab8b-5afe6b2ca78e";
        let prompt = format!("--resume={LIVE}");
        for args in [
            os(&["--system-prompt", "--", "--resume", WRAPPER]),
            os(&["--resume", WRAPPER, "--append-system-prompt", &prompt]),
            os(&["--system-prompt", "--fork-session", "--resume", WRAPPER]),
        ] {
            assert_eq!(launch_session(&args), Some(WRAPPER), "{args:?}");
        }
    }

    #[test]
    fn the_current_session_follows_a_fork_without_its_own_session_start() {
        // A fork continues under a new ID with no SessionStart for it; its turns carry the
        // new ID, so a renewal must resume that one (SAW-12882).
        let text = concat!(
            r#"{"at":1,"event":"SessionStart","session_id":"s-1"}"#,
            "\n",
            r#"{"at":2,"event":"UserPromptSubmit","session_id":"s-fork"}"#,
            "\n",
            r#"{"at":3,"event":"Stop","session_id":"s-fork"}"#,
        );
        let idle = idle_state(&parse_events(text));
        assert_eq!(idle.session.as_deref(), Some("s-fork"));
        assert_eq!(idle.since, Some(3));
        // Read in two chunks (the monitor reads incrementally): the same answer.
        let mut split = idle_state(&parse_events(&text[..text.find("\n{\"at\":3").unwrap()]));
        fold(
            &mut split,
            &parse_events(r#"{"at":3,"event":"Stop","session_id":"s-fork"}"#),
        );
        assert_eq!(split, idle);
    }

    #[test]
    fn a_late_session_end_of_the_old_session_never_moves_the_resume_back() {
        // /clear ends s-1 and starts s-2; a SessionEnd of s-1 that lands after s-2 started
        // must keep s-2 current: s-1 is gone (SAW-12882 review).
        let text = concat!(
            r#"{"at":1,"event":"SessionStart","session_id":"s-1"}"#,
            "\n",
            r#"{"at":2,"event":"SessionStart","session_id":"s-2"}"#,
            "\n",
            r#"{"at":3,"event":"SessionEnd","session_id":"s-1","reason":"clear"}"#,
        );
        let idle = idle_state(&parse_events(text));
        assert_eq!(idle.session.as_deref(), Some("s-2"));
        // The end of a session that is no longer current does not end the current one.
        assert_eq!(idle.ended, None);
        // Read alone (a new chunk), it does not move the session either.
        let mut idle = idle_state(&parse_events(&text[..text.rfind('\n').unwrap()]));
        fold(
            &mut idle,
            &parse_events(r#"{"at":3,"event":"SessionEnd","session_id":"s-1"}"#),
        );
        assert_eq!(idle.session.as_deref(), Some("s-2"));
        assert_eq!(idle.ended, None);
    }

    #[test]
    fn a_new_session_id_after_an_end_clears_the_end() {
        // A session that ended, then Claude goes on under a new ID with no SessionStart (a
        // fork or an ID-changing resume): Claude is not exiting, so renewal stays possible
        // (SAW-12882 Architect review).
        let text = concat!(
            r#"{"at":1,"event":"SessionStart","session_id":"s-1"}"#,
            "\n",
            r#"{"at":2,"event":"SessionEnd","session_id":"s-1","reason":"other"}"#,
            "\n",
            r#"{"at":3,"event":"UserPromptSubmit","session_id":"s-fork"}"#,
        );
        let idle = idle_state(&parse_events(text));
        assert_eq!(idle.session.as_deref(), Some("s-fork"));
        assert_eq!(idle.ended, None);
    }

    #[test]
    fn a_rate_limited_turn_failure_is_a_limit_event_that_also_ends_the_turn() {
        let text = concat!(
            r#"{"at":1,"event":"SessionStart","session_id":"s-1"}"#,
            "\n",
            r#"{"at":2,"event":"UserPromptSubmit","session_id":"s-1"}"#,
            "\n",
            r#"{"at":3,"event":"StopFailure","session_id":"s-1","error":"rate_limit"}"#,
            "\n",
            r#"{"at":4,"event":"StopFailure","session_id":"s-1","error":"overloaded"}"#,
        );
        assert_eq!(
            parse_events(text),
            vec![
                (1, Event::SessionStart("s-1".into())),
                (2, Event::Prompt),
                (3, Event::Limited("s-1".into())),
                (4, Event::Failed),
            ]
        );
        let events = parse_events(text);
        let idle = idle_state(&events[..3]);
        assert_eq!(idle.since, Some(3));
        assert_eq!(idle.limited, Some(("s-1".to_string(), 3)));
        // A new prompt or a new session clears it: only the latest turn counts.
        let mut idle = idle_state(&events[..3]);
        fold(&mut idle, &[(5, Event::Prompt)]);
        assert_eq!(idle.limited, None);
        let mut idle = idle_state(&events[..3]);
        fold(&mut idle, &[(5, Event::SessionStart("s-2".into()))]);
        assert_eq!(idle.limited, None);
    }

    #[test]
    fn the_hook_keeps_only_a_known_error_type_of_a_failed_turn() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let dir = sessions.join("run-x");
        std::fs::create_dir_all(&dir).unwrap();
        let input = |error: &str| {
            serde_json::json!({"hook_event_name": "StopFailure", "session_id": "s-1",
                "error": error, "error_details": "secret detail",
                "last_assistant_message": "secret text"})
            .to_string()
        };
        record_hook(&sessions, &dir, &input("rate_limit"), 1).unwrap();
        record_hook(&sessions, &dir, &input("something new"), 2).unwrap();
        let stop = serde_json::json!({"hook_event_name": "Stop", "session_id": "s-1",
            "error": "rate_limit"});
        record_hook(&sessions, &dir, &stop.to_string(), 3).unwrap();
        let log = std::fs::read_to_string(dir.join("events")).unwrap();
        assert!(!log.contains("secret"), "{log}");
        let errors: Vec<serde_json::Value> = log
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["error"].clone())
            .collect();
        assert_eq!(
            errors,
            vec![
                serde_json::json!("rate_limit"),
                serde_json::json!("unknown"),
                serde_json::Value::Null
            ]
        );
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn events_are_parsed_and_damaged_lines_skipped() {
        let text = concat!(
            r#"{"at":1,"event":"SessionStart","session_id":"s-1"}"#,
            "\n",
            r#"{"at":2,"event":"UserPromptSubmit","session_id":"s-1"}"#,
            "\nnot json\n",
            r#"{"at":3,"event":"Stop","session_id":"s-1"}"#,
            "\n",
            r#"{"at":4,"event":"Notification","notification_type":"idle_prompt"}"#,
            "\n",
            r#"{"at":5,"event":"Notification","notification_type":"permission_prompt"}"#,
            "\n",
            r#"{"at":6,"event":"PreToolUse"}"#,
        );
        assert_eq!(
            parse_events(text),
            vec![
                (1, Event::SessionStart("s-1".into())),
                (2, Event::Prompt),
                (3, Event::Stop),
                (4, Event::IdlePrompt),
            ]
        );
    }

    #[test]
    fn idle_follows_the_last_turn_and_the_latest_session() {
        use Event::*;
        let busy = [(1, SessionStart("a".into())), (2, Prompt)];
        assert_eq!(
            idle_state(&busy),
            Idle {
                session: Some("a".into()),
                session_since: Some(1),
                since: None,
                limited: None,
                ended: None,
                auth_failed: None,
                observed_events: 2,
                ..Default::default()
            }
        );
        let idle = [(1, SessionStart("a".into())), (2, Prompt), (3, Stop)];
        assert_eq!(
            idle_state(&idle),
            Idle {
                session: Some("a".into()),
                session_since: Some(1),
                since: Some(3),
                limited: None,
                ended: None,
                auth_failed: None,
                auth_failed_interrupted: Some(false),
                observed_events: 3,
                ..Default::default()
            }
        );
        // A new session (/clear, /resume) replaces the old one and starts idle.
        let switched = [
            (1, SessionStart("a".into())),
            (2, Prompt),
            (5, SessionStart("b".into())),
        ];
        assert_eq!(
            idle_state(&switched),
            Idle {
                session: Some("b".into()),
                session_since: Some(5),
                since: Some(5),
                limited: None,
                ended: None,
                auth_failed: None,
                observed_events: 3,
                ..Default::default()
            }
        );
        // idle_prompt keeps the earlier idle start.
        let later = [(1, SessionStart("a".into())), (3, Stop), (9, IdlePrompt)];
        assert_eq!(idle_state(&later).since, Some(3));
        assert_eq!(idle_state(&[]), Idle::default());
    }

    #[test]
    fn fresh_args_strip_session_selectors_but_keep_the_prompt() {
        use super::super::failover::fresh_args;

        let got = fresh_args(&os(&[
            "--dangerously-skip-permissions",
            "--resume",
            "old-1",
            "--model",
            "opus",
            "-c",
            "--continue",
            "--resume=old-2",
            "--session-id",
            "fixed",
            "--session-id=fixed2",
            "--fork-session",
            "-r",
            "0b7a5c1e-1111-2222-3333-444455556666",
            "first request",
        ]))
        .unwrap();
        assert_eq!(
            got,
            os(&[
                "--dangerously-skip-permissions",
                "--model",
                "opus",
                "--",
                "first request"
            ])
        );
        // A bare -r (interactive picker) takes no value; the next flag stays.
        assert_eq!(
            fresh_args(&os(&["-r", "--verbose"])).unwrap(),
            os(&["--verbose"])
        );
        // A bare --resume (interactive picker) takes no value either.
        assert_eq!(
            fresh_args(&os(&["--resume", "--model", "opus"])).unwrap(),
            os(&["--model", "opus"])
        );
        let literal_flags = os(&["--system-prompt", "--resume=example", "--", "--print"]);
        assert_eq!(fresh_args(&literal_flags).unwrap(), literal_flags);
        assert!(!is_one_shot(&literal_flags));
        for print in ["-p", "--print"] {
            let args = os(&[print, "hi"]);
            assert!(is_one_shot(&args));
            assert!(fresh_args(&args).is_err());
        }
    }

    fn inputs<'a>(idle: &'a Idle) -> Inputs<'a> {
        Inputs {
            now: 10_000_000,
            held_revision: "r1",
            held_expires_at: 10_240_000,
            server_revision: "r2",
            server_expires_at: 40_000_000,
            idle,
            idle_after_ms: IDLE_AFTER_STOP_MS,
            tty_gate_ms: TTY_IDLE_MS,
            tty_idle_ms: Some(TTY_IDLE_MS),
            restarts_last_hour: 0,
        }
    }

    #[test]
    fn a_turn_that_ends_in_an_api_error_is_idle_too() {
        // Claude Code 2.1.295 ends a failed turn (a 401 on a revoked token) with
        // StopFailure, not Stop (SAW-12610 repro, 10-08 17:13).
        let text = [
            r#"{"at":1,"event":"SessionStart","session_id":"s"}"#,
            r#"{"at":2,"event":"UserPromptSubmit","session_id":"s"}"#,
            r#"{"at":3,"event":"StopFailure","session_id":"s"}"#,
        ]
        .join("\n");
        let events = parse_events(&text);
        assert_eq!(events.last(), Some(&(3, Event::Failed)));
        assert_eq!(
            idle_state(&events),
            Idle {
                session: Some("s".into()),
                session_since: Some(1),
                since: Some(3),
                limited: None,
                ended: None,
                auth_failed: None,
                observed_events: 3,
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_near_expiry_token_restarts_only_an_idle_claude() {
        let idle = Idle {
            session: Some("s".into()),
            since: Some(10_000_000 - IDLE_AFTER_STOP_MS),
            ..Default::default()
        };
        assert_eq!(decide(&inputs(&idle)), Decision::Restart);
        // Same revision: the held token is still the live one.
        let mut same = inputs(&idle);
        same.server_revision = "r1";
        assert_eq!(decide(&same), Decision::Keep);
        let mut healthy = inputs(&idle);
        healthy.held_expires_at = 20_000_000;
        assert_eq!(decide(&healthy), Decision::Keep);
        // Busy, too recent, typing, no session, or the budget used up. Extra processes in
        // Claude's group are no gate: this valid held token is within its expiry margin.
        let busy = Idle {
            session: Some("s".into()),
            since: None,
            ..Default::default()
        };
        assert!(matches!(decide(&inputs(&busy)), Decision::Wait(_)));
        let recent = Idle {
            session: Some("s".into()),
            since: Some(10_000_000 - 1_000),
            ..Default::default()
        };
        assert!(matches!(decide(&inputs(&recent)), Decision::Wait(_)));
        let mut typing = inputs(&idle);
        typing.tty_idle_ms = Some(30_000);
        assert!(matches!(decide(&typing), Decision::Wait(_)));
        let nosession = Idle {
            session: None,
            since: Some(0),
            ..Default::default()
        };
        assert!(matches!(decide(&inputs(&nosession)), Decision::Wait(_)));
        let mut budget = inputs(&idle);
        budget.restarts_last_hour = RESTARTS_PER_HOUR;
        assert!(matches!(decide(&budget), Decision::Wait(_)));
        // No terminal: the input gate does not apply.
        let mut headless = inputs(&idle);
        headless.tty_idle_ms = None;
        assert_eq!(decide(&headless), Decision::Restart);
    }

    #[test]
    fn expiry_and_auth_failure_skip_the_quiet_delay_after_idle() {
        let idle = Idle {
            session: Some("s".into()),
            since: Some(9_999_000),
            ..Default::default()
        };
        let mut expired = inputs(&idle);
        expired.held_expires_at = expired.now - 1;
        expired.tty_idle_ms = Some(1_000);
        assert_eq!(decide(&expired), Decision::Restart);
        let auth = Idle {
            auth_failed: Some(9_999_000),
            ..idle
        };
        let mut revoked = inputs(&auth);
        revoked.tty_idle_ms = Some(1_000);
        assert_eq!(decide(&revoked), Decision::Restart);
    }

    #[test]
    fn dead_token_recovery_overrides_running_turn_and_restart_budget() {
        // A dead token cannot make progress, even with terminal input or a running turn.
        let idle = Idle {
            session: Some("s".into()),
            since: Some(10_000_000 - 1_000),
            ..Default::default()
        };
        let mut expired = inputs(&idle);
        expired.held_expires_at = expired.now - 1;
        expired.tty_idle_ms = Some(5_000);
        assert_eq!(decide(&expired), Decision::Restart);
        // A running turn and the hourly budget no longer defer recovery.
        let busy = Idle {
            session: Some("s".into()),
            since: None,
            ..Default::default()
        };
        let mut running = inputs(&busy);
        running.held_expires_at = running.now - 1;
        assert_eq!(decide(&running), Decision::Restart);
        let mut budget = expired;
        budget.restarts_last_hour = RESTARTS_PER_HOUR;
        assert_eq!(decide(&budget), Decision::Restart);
    }

    #[cfg(unix)]
    #[test]
    fn cron_activity_uses_only_current_session_scheduler_turns_and_tracks_appends() {
        use std::io::Write;
        let directory = tempfile::tempdir().unwrap();
        let transcript = directory.path().join("transcript.jsonl");
        atomic_in_existing_dir(
            &directory.path().join("model-transcript.json"),
            &serde_json::json!({"path":transcript,"session_id":"s"}),
        )
        .unwrap();
        let row = |session: &str, kind: &str, source: &str, sidechain: bool, at: i64| {
            serde_json::json!({"type":kind,"sessionId":session,"wakeupSource":source,
                "isSidechain":sidechain,"timestamp":chrono::DateTime::from_timestamp_millis(at).unwrap().to_rfc3339()})
        };
        let mut file = std::fs::File::create(&transcript).unwrap();
        let mut activity = CronActivity::default();
        for ignored in [
            row("other", "user", "schedule_wakeup", false, 1000),
            row("s", "assistant", "schedule_wakeup", false, 1000),
            row("s", "user", "schedule_wakeup", true, 1000),
            row("s", "user", "human", false, 1000),
        ] {
            writeln!(file, "{ignored}").unwrap();
        }
        assert_eq!(activity.last_fire(directory.path(), "s"), None);
        writeln!(file, "{}", row("s", "user", "schedule_wakeup", false, 2000)).unwrap();
        // A large tool response after the fire must not hide it from a tail scan.
        writeln!(
            file,
            "{}",
            serde_json::json!({"type":"user","message":{"content":"x".repeat(2 << 20)}})
        )
        .unwrap();
        assert_eq!(activity.last_fire(directory.path(), "s"), Some(2000));
        write!(file, "{}", row("s", "user", "loop_wakeup", false, 3000)).unwrap();
        assert_eq!(activity.last_fire(directory.path(), "s"), Some(2000));
        writeln!(file).unwrap();
        assert_eq!(activity.last_fire(directory.path(), "s"), Some(3000));
        assert_eq!(activity.last_fire(directory.path(), "other"), None);
        writeln!(file, "{}", serde_json::json!({"type":"user","sessionId":"s","turnOrigin":"scheduled","timestamp":"1970-01-01T00:00:04Z"})).unwrap();
        assert_eq!(activity.last_fire(directory.path(), "s"), Some(4000));
        // Transcript rotation within this conversation cannot erase its cooldown.
        std::fs::write(&transcript, "").unwrap();
        assert_eq!(activity.last_fire(directory.path(), "s"), Some(4000));
        // Losing the source after observation cannot erase the cooldown.
        std::fs::remove_file(&transcript).unwrap();
        assert_eq!(activity.last_fire(directory.path(), "s"), Some(4000));
    }

    #[test]
    fn incremental_same_session_hooks_preserve_the_unresolved_auth_failure() {
        let mut idle = Idle::default();
        for (at, event) in [
            (1, "SessionStart"),
            (2, "StopFailure"),
            (3, "Notification"),
            (4, "UserPromptSubmit"),
            (5, "StopFailure"),
        ] {
            let error = if at == 2 {
                "authentication_failed"
            } else {
                "overloaded"
            };
            fold(
                &mut idle,
                &parse_events(
                    &serde_json::json!({
                "at":at,"event":event,"session_id":"s","error":error,
                "notification_type":"idle_prompt"})
                    .to_string(),
                ),
            );
            if at >= 2 {
                assert_eq!(idle.auth_failed, Some(2));
            }
        }
        fold(
            &mut idle,
            &parse_events(r#"{"at":6,"event":"UserPromptSubmit","session_id":"another"}"#),
        );
        assert_eq!(idle.auth_failed, None);
    }

    #[test]
    fn a_failed_authentication_stays_unresolved_until_success_or_relaunch() {
        // A forced rotation revokes the held token before its expiry: the failed turn says so.
        let text = [
            r#"{"at":1,"event":"SessionStart","session_id":"s"}"#,
            r#"{"at":2,"event":"UserPromptSubmit","session_id":"s"}"#,
            r#"{"at":3,"event":"StopFailure","session_id":"s","error":"authentication_failed"}"#,
            r#"{"at":4,"event":"UserPromptSubmit","session_id":"s"}"#,
            r#"{"at":5,"event":"StopFailure","session_id":"s","error":"authentication_failed"}"#,
        ]
        .join("\n");
        let idle = idle_state(&parse_events(&text));
        assert_eq!(idle.auth_failed, Some(5));
        assert_eq!(idle.since, Some(5));
        let mut typing = inputs(&idle);
        typing.now = 6;
        typing.tty_idle_ms = Some(1_000);
        assert!(held_token_dead(&typing));
        assert_eq!(decide(&typing), Decision::Restart);
        // Same revision: the server has no newer token yet, so nothing to follow.
        typing.server_revision = "r1";
        assert_eq!(decide(&typing), Decision::Keep);
        // A different conversation must not inherit another session's failure.
        let mut events = parse_events(&text);
        events.push((7, Event::SessionStart("s2".into())));
        let cleared = idle_state(&events);
        assert_eq!(cleared.auth_failed, None);
        let mut still = inputs(&cleared);
        still.now = 8;
        assert!(!held_token_dead(&still));
        // Neither another API failure nor an idle notification proves the token works.
        let mut recovering = cleared.clone();
        fold(&mut recovering, &parse_events(&[
            r#"{"at":9,"event":"UserPromptSubmit","session_id":"s2"}"#,
            r#"{"at":10,"event":"StopFailure","session_id":"s2","error":"overloaded"}"#,
            r#"{"at":11,"event":"Notification","session_id":"s2","notification_type":"idle_prompt"}"#,
        ].join("\n")));
        assert_eq!(recovering.auth_failed, None);
        fold(
            &mut recovering,
            &parse_events(r#"{"at":12,"event":"Stop","session_id":"s2"}"#),
        );
        assert_eq!(recovering.auth_failed, None);
        assert!(!held_token_dead(&inputs(&recovering)));
        // A relaunch on the new token starts a new event log: alive again.
        let fresh = idle_state(&parse_events(
            r#"{"at":9,"event":"SessionStart","session_id":"s"}"#,
        ));
        let mut alive = inputs(&fresh);
        alive.now = 10;
        assert!(!held_token_dead(&alive));
    }

    #[test]
    fn a_new_revision_without_a_later_expiry_is_not_followed() {
        let idle = Idle {
            session: Some("s".into()),
            since: Some(0),
            ..Default::default()
        };
        let mut older = inputs(&idle);
        older.server_expires_at = older.held_expires_at;
        assert!(matches!(decide(&older), Decision::Wait(_)));
    }
    #[test]
    fn a_hook_event_keeps_only_safe_fields() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let dir = sessions.join("run-abc");
        std::fs::create_dir_all(&dir).unwrap();
        let input = r#"{"hook_event_name":"Stop","session_id":"s-1","transcript_path":"/x","prompt":"secret text","cwd":"/y"}"#;
        record_hook(&sessions, &dir, input, 42).unwrap();
        record_hook(
            &sessions,
            &dir,
            r#"{"hook_event_name":"Notification","notification_type":"idle_prompt","message":"m"}"#,
            43,
        )
        .unwrap();
        let text = std::fs::read_to_string(dir.join("events")).unwrap();
        assert!(
            !text.contains("secret") && !text.contains("transcript"),
            "{text}"
        );
        assert_eq!(
            parse_events(&text),
            vec![
                (42, Event::Session("s-1".into())),
                (42, Event::Stop),
                (43, Event::IdlePrompt)
            ]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("events"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_hook_that_cannot_record_leaves_the_error_marker() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let dir = sessions.join("run-z");
        // `events` is a directory: the append fails.
        std::fs::create_dir_all(dir.join("events")).unwrap();
        let input = r#"{"hook_event_name":"UserPromptSubmit","session_id":"s"}"#;
        assert!(record_hook(&sessions, &dir, input, 1).is_err());
        assert!(dir.join("hook-error").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_hook_that_cannot_lock_admission_leaves_the_error_marker() {
        for lock in ["hook.lock", "restart.lock"] {
            let home = tempfile::tempdir().unwrap();
            let sessions = home.path().join("sessions");
            let dir = sessions.join("run-test");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::create_dir(dir.join(lock)).unwrap();
            assert!(
                record_hook(
                    &sessions,
                    &dir,
                    r#"{"hook_event_name":"UserPromptSubmit","session_id":"s"}"#,
                    1
                )
                .is_err()
            );
            assert!(dir.join("hook-error").exists());
            assert!(!dir.join("events").exists());
            assert!(
                !dir.join(format!("hook-pending.{}", std::process::id()))
                    .exists()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_session_end_waiting_for_admission_vetoes_auth_recovery() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join(".claudectl/server/sessions");
        let dir = sessions.join("run-exit-intent");
        std::fs::create_dir_all(&dir).unwrap();
        let lock = super::super::restart_gate::admission(&dir).unwrap();
        let worker = std::thread::spawn({
            let sessions = sessions.clone();
            let dir = dir.clone();
            move || {
                record_hook(
                    &sessions,
                    &dir,
                    r#"{"hook_event_name":"SessionEnd","session_id":"s"}"#,
                    42,
                )
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let intent = |id: &str, since| {
            session_end_intent(
                &dir,
                &Idle {
                    session: Some(id.to_owned()),
                    session_since: since,
                    ..Default::default()
                },
            )
        };
        while intent("s", None).unwrap().is_none() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(intent("s", None).unwrap(), Some(SessionEnd::Stop));
        assert_eq!(intent("another-session", None).unwrap(), None);
        let (mut child, mut gate, idle) = idle_hook_gate(root.path(), &dir);
        assert!(!gate.check(
            &idle,
            super::super::restart_gate::Cause::AuthRecovery,
            i64::MAX
        ));
        drop(lock);
        worker.join().unwrap().unwrap();
        assert_eq!(intent("s", None).unwrap(), Some(SessionEnd::Stop));
        assert_eq!(intent("s", Some(43)).unwrap(), None);
        drop(child.stdin.take());
        child.wait().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn option_b_quiet_defers_a_hook_waiting_for_admission() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join(".claudectl/server/sessions");
        let dir = sessions.join("run-hook-lock");
        std::fs::create_dir_all(&dir).unwrap();
        let lock = super::super::restart_gate::hook_admission(&dir).unwrap();
        std::fs::remove_file(dir.join("hook.lock.opened")).unwrap();
        let worker = std::thread::spawn({
            let sessions = sessions.clone();
            let dir = dir.clone();
            move || {
                record_hook(
                    &sessions,
                    &dir,
                    r#"{"hook_event_name":"UserPromptSubmit","session_id":"s"}"#,
                    1,
                )
            }
        });
        let opened = dir.join("hook.lock.opened");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while !opened.exists() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(opened.exists(), "hook worker did not open hook.lock");
        assert!(std::fs::read_dir(&dir).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("hook-pending.")
        }));
        let (mut child, mut gate, idle) = idle_hook_gate(root.path(), &dir);
        let start = std::time::Instant::now();
        assert!(!gate.check_at(
            &idle,
            super::super::restart_gate::Cause::Renewal,
            i64::MAX,
            start
        ));
        let admitted = gate.check_at(
            &idle,
            super::super::restart_gate::Cause::Renewal,
            i64::MAX,
            start + std::time::Duration::from_secs(600),
        );
        drop(lock);
        assert!(worker.join().unwrap().is_ok());
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(
            !admitted,
            "a hook waiting for admission must remain visible after the quiet window"
        );
        let status: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("restart-status.json")).unwrap())
                .unwrap();
        assert_eq!(status["deferred"], true);
        assert_eq!(status["reason"], "queued_hook");
    }

    #[cfg(unix)]
    #[test]
    fn a_waiting_prompt_blocks_restart_after_the_quiet_window() {
        use super::super::restart_gate::{Cause, hook_admission};
        for cause in [Cause::Renewal, Cause::Failover] {
            let root = tempfile::tempdir().unwrap();
            let sessions = root.path().join(".claudectl/server/sessions");
            let dir = sessions.join("run-waiting-prompt");
            std::fs::create_dir_all(&dir).unwrap();
            let (mut child, mut gate, idle) = idle_hook_gate(root.path(), &dir);
            let start = std::time::Instant::now();
            assert!(!gate.check_at(&idle, cause, i64::MAX, start));
            let ready = start + std::time::Duration::from_secs(600);
            assert!(gate.check_at(&idle, cause, i64::MAX, ready));
            let lock = hook_admission(&dir).unwrap();
            let opened = dir.join("hook.lock.opened");
            std::fs::remove_file(&opened).unwrap();
            let worker = std::thread::spawn({
                let sessions = sessions.clone();
                let dir = dir.clone();
                move || {
                    record_hook(
                        &sessions,
                        &dir,
                        r#"{"hook_event_name":"UserPromptSubmit","session_id":"s"}"#,
                        1,
                    )
                }
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !opened.exists() && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
            let waiting = opened.exists();
            let admitted = gate.check_at(&idle, cause, i64::MAX, ready);
            let status: serde_json::Value =
                serde_json::from_slice(&std::fs::read(dir.join("restart-status.json")).unwrap())
                    .unwrap();
            drop(lock);
            let recorded = worker.join().unwrap();
            drop(child.stdin.take());
            child.wait().unwrap();
            assert!(waiting, "hook worker did not reach hook admission");
            assert!(recorded.is_ok());
            assert!(
                !admitted,
                "a prompt waiting for hook admission must block {cause:?}"
            );
            assert_eq!(status["reason"], "queued_hook");
            assert_eq!(status["deferred"], true);
        }
    }

    #[cfg(unix)]
    fn idle_hook_gate(
        home: &std::path::Path,
        dir: &std::path::Path,
    ) -> (std::process::Child, super::super::restart_gate::Gate, Idle) {
        use std::os::unix::process::CommandExt;
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "read -r _"])
            .stdin(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let gate = super::super::restart_gate::Gate::new(home, dir, child.id(), "work");
        let idle = Idle {
            session: Some("s".into()),
            since: Some(1),
            ..Default::default()
        };
        (child, gate, idle)
    }

    #[cfg(unix)]
    #[test]
    fn a_hook_reading_input_blocks_admission_before_the_quiet_window() {
        struct WaitingInput {
            started: std::sync::mpsc::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
            input: std::io::Cursor<Vec<u8>>,
        }
        impl std::io::Read for WaitingInput {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if self.input.position() == 0 {
                    self.started.send(()).unwrap();
                    self.release.recv().unwrap();
                }
                self.input.read(buffer)
            }
        }
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join(".claudectl/server/sessions");
        let dir = sessions.join("run-input");
        std::fs::create_dir_all(&dir).unwrap();
        let (started, reading) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let worker = std::thread::spawn({
            let sessions = sessions.clone();
            let dir = dir.clone();
            move || {
                hook_from(
                    &sessions,
                    &dir,
                    WaitingInput {
                        started,
                        release: resume,
                        input: std::io::Cursor::new(
                            br#"{"hook_event_name":"UserPromptSubmit","session_id":"s"}"#.to_vec(),
                        ),
                    },
                    1,
                    false,
                )
            }
        });
        reading
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        let (mut child, mut gate, idle) = idle_hook_gate(root.path(), &dir);
        let admitted = gate.check(&idle, super::super::restart_gate::Cause::Failover, i64::MAX);
        release.send(()).unwrap();
        worker.join().unwrap().unwrap();
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(
            !admitted,
            "a hook reading input must block restart admission"
        );
        let status: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("restart-status.json")).unwrap())
                .unwrap();
        assert_eq!(status["reason"], "queued_hook");
    }

    #[test]
    fn oversized_or_malformed_hook_input_leaves_the_error_marker() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        for (name, input) in [
            ("run-big", vec![b'x'; HOOK_INPUT_LIMIT + 1]),
            ("run-bad", b"not json".to_vec()),
        ] {
            let dir = sessions.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            assert!(hook_from(&sessions, &dir, std::io::Cursor::new(input), 1, false).is_err());
            assert!(dir.join("hook-error").exists(), "{name}");
        }
        // A good event still records and leaves no marker.
        let dir = sessions.join("run-ok");
        std::fs::create_dir_all(&dir).unwrap();
        let good = br#"{"hook_event_name":"Stop","session_id":"s"}"#.to_vec();
        hook_from(&sessions, &dir, std::io::Cursor::new(good), 1, false).unwrap();
        assert!(!dir.join("hook-error").exists());
        // Outside the sessions root nothing is written at all.
        let outside = root.path().join("run-out");
        std::fs::create_dir_all(&outside).unwrap();
        assert!(
            hook_from(
                &sessions,
                &outside,
                std::io::Cursor::new(b"x".to_vec()),
                1,
                false
            )
            .is_err()
        );
        assert!(!outside.join("hook-error").exists());
    }

    #[test]
    fn a_hook_writes_only_into_a_session_directory() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let outside = root.path().join("run-x");
        std::fs::create_dir_all(&outside).unwrap();
        let input = r#"{"hook_event_name":"Stop","session_id":"s"}"#;
        assert!(record_hook(&sessions, &outside, input, 1).is_err());
        assert!(record_hook(&sessions, &sessions.join("other"), input, 1).is_err());
        #[cfg(unix)]
        {
            let dir = sessions.join("run-y");
            std::fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink(root.path().join("elsewhere"), dir.join("events")).unwrap();
            assert!(record_hook(&sessions, &dir, input, 1).is_err());
            assert!(!root.path().join("elsewhere").exists());
        }
    }
}

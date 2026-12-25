//! The account model that `claudectl status`, `claudectl run` and the server dashboard
//! share (SAW-12677): how a typed name resolves, what state an account is in, and which
//! account to use. One implementation, so the terminal and the web never disagree.
use anyhow::{Result, bail};

const WEEK: &str = "week";
const FABLE: &str = "Fable";
const OPUS: &str = "Opus";
const SONNET: &str = "Sonnet";

/// One usage window: its label, percent used, and reset time (Unix seconds) when known.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub name: &'static str,
    pub used: Option<f64>,
    pub resets_at: Option<i64>,
}

impl Window {
    pub(crate) fn is_weekly(&self) -> bool {
        matches!(self.name, WEEK | FABLE | OPUS | SONNET)
    }
}

/// The windows of a usage response, in display order: 5h and week always, then Fable,
/// Opus and Sonnet when the response has them.
pub fn windows(usage: &crate::api::UsageResponse) -> Vec<Window> {
    let window = |name, w: Option<&crate::api::UsageWindow>| Window {
        name,
        used: w
            .and_then(|w| w.utilization)
            .filter(|n| n.is_finite() && *n >= 0.0),
        resets_at: w.and_then(crate::api::UsageWindow::reset_timestamp),
    };
    let week = window(WEEK, usage.seven_day.as_ref());
    let mut five_hour = window("5h", usage.five_hour.as_ref());
    // Interpret an absent five-hour window as unopened when weekly usage is known.
    if usage.five_hour.is_none() && week.used.is_some() {
        five_hour.used = Some(0.0);
    }
    let week_reset = week.resets_at;
    let mut out = vec![five_hour, week];
    if let Some(fable) = usage.fable_weekly() {
        out.push(Window {
            name: FABLE,
            used: fable.percent.filter(|n| n.is_finite() && *n >= 0.0),
            resets_at: fable.reset_timestamp().or(week_reset),
        });
    }
    if usage.seven_day_opus.is_some() {
        out.push(window(OPUS, usage.seven_day_opus.as_ref()));
    }
    if usage.seven_day_sonnet.is_some() {
        out.push(window(SONNET, usage.seven_day_sonnet.as_ref()));
    }
    out
}

/// `in 7h 52m`-style time from `now` to `at`.
pub fn until(at: i64, now: i64) -> String {
    let secs = at.saturating_sub(now);
    if secs <= 0 {
        return "now".into();
    }
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3_600, secs % 3_600 / 60);
    if d > 0 {
        format!("in {d}d {h}h")
    } else if h > 0 {
        format!("in {h}h {m}m")
    } else {
        format!("in {}m", m.max(1))
    }
}

/// One row per window for a detail view: name, percent used, and the reset as time from
/// now plus the local clock time (`in 7h 52m (Fri 08:10)`), never a raw timestamp.
pub fn detail_rows(usage: &crate::api::UsageResponse, now: i64) -> Vec<[String; 3]> {
    windows(usage)
        .into_iter()
        .map(|w| {
            let reset = w.resets_at.map_or_else(
                || "-".to_string(),
                |at| {
                    let clock = chrono::DateTime::from_timestamp(at, 0)
                        .map(|t| {
                            t.with_timezone(&chrono::Local)
                                .format("%a %H:%M")
                                .to_string()
                        })
                        .unwrap_or_default();
                    format!("{} ({clock})", until(at, now))
                },
            );
            [
                w.name.to_string(),
                w.used.map_or_else(|| "-".into(), |p| format!("{p:.0}%")),
                reset,
            ]
        })
        .collect()
}

/// Above this a window is low.
pub const LOW: f64 = 80.0;

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Ready,
    /// A window is above `LOW`.
    Low {
        window: &'static str,
    },
    /// A window is full: the account cannot be used until it resets.
    Limit {
        window: &'static str,
        resets_at: Option<i64>,
    },
    /// No usable figure for 5h or week after interpreting an unopened window.
    Unknown,
}

/// The state of an account from its windows. A full window (Fable included) is a limit;
/// otherwise an unusable 5h or week figure makes the whole account unknown.
pub fn state(windows: &[Window]) -> State {
    let known: Vec<_> = windows.iter().filter(|w| w.used.is_some()).collect();
    if let Some(full) = known.iter().find(|w| w.used >= Some(100.0)) {
        return State::Limit {
            window: full.name,
            resets_at: full.resets_at,
        };
    }
    if ["5h", WEEK]
        .iter()
        .any(|name| !known.iter().any(|w| w.name == *name))
    {
        return State::Unknown;
    }
    match known.iter().find(|w| w.used > Some(LOW)) {
        Some(low) => State::Low { window: low.name },
        None => State::Ready,
    }
}

/// An account as the picker sees it.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub name: String,
    pub windows: Vec<Window>,
    /// The usage figures are current enough to choose on.
    pub fresh: bool,
    /// Usage-based billing: never picked automatically.
    pub billed: bool,
}

/// Why an account lacks fresh included capacity, including for named service jobs.
pub fn capacity_reason(c: &Candidate) -> Option<String> {
    if !c.fresh {
        return Some("usage is unavailable or stale".into());
    }
    if c.billed {
        return Some("extra usage billing is enabled or unknown".into());
    }
    match state(&c.windows) {
        State::Unknown => return Some("5h or weekly usage is missing".into()),
        State::Limit { window, .. } => return Some(format!("{window} window is exhausted")),
        _ => {}
    }
    None
}

/// Why an account cannot be picked automatically. Named choices keep the capacity rules.
pub fn selection_reason(c: &Candidate) -> Option<String> {
    // Only linked server aliases contain a slash. They share the underlying
    // login's usage, so they must never create a second automatic candidate.
    if c.name.contains('/') {
        return Some("linked alias requires explicit selection".into());
    }
    if let Some(reason) = capacity_reason(c) {
        return Some(reason);
    }
    if c.windows
        .iter()
        .any(|w| w.name == WEEK && w.used >= Some(95.0))
    {
        return Some("5% or less weekly headroom remains".into());
    }
    None
}

/// Per-account reasons for an automatic selection refusal.
pub fn selection_failures(candidates: &[Candidate]) -> String {
    candidates
        .iter()
        .filter_map(|c| selection_reason(c).map(|reason| format!("  {}: {reason}", c.name)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The account to use: fresh, not billed, no full window, more than 5% weekly room;
/// then the soonest known weekly
/// reset hour, the most weekly room, and the name. Unknown reset times sort last.
pub fn best(candidates: &[Candidate]) -> Option<usize> {
    let week_reset_hour = |c: &Candidate| {
        c.windows
            .iter()
            .find(|w| w.name == WEEK)
            .and_then(|w| w.resets_at)
            .map(|at| at.div_euclid(3_600))
            .unwrap_or(i64::MAX)
    };
    let week_used = |c: &Candidate| {
        c.windows
            .iter()
            .find(|w| w.name == WEEK)
            .and_then(|w| w.used)
            .unwrap_or(f64::MAX)
    };
    candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| selection_reason(c).is_none())
        .min_by(|(_, a), (_, b)| {
            week_reset_hour(a)
                .cmp(&week_reset_hour(b))
                .then_with(|| week_used(a).total_cmp(&week_used(b)))
                .then_with(|| a.name.cmp(&b.name))
        })
        .map(|(i, _)| i)
}

fn local_part(name: &str) -> &str {
    name.split_once('@').map_or(name, |(local, _)| local)
}

/// Combine local and server aliases for selection. A migrated profile can appear in both lists.
pub fn combined_aliases(
    mut local: Vec<String>,
    server: impl IntoIterator<Item = String>,
) -> Vec<String> {
    for alias in server {
        if !local.iter().any(|name| name.eq_ignore_ascii_case(&alias)) {
            local.push(alias);
        }
    }
    local
}

/// Omit a shared email domain only when the local part still selects this alias.
pub fn short_names<S: AsRef<str>>(names: &[S]) -> Vec<String> {
    let mut domains = std::collections::HashMap::new();
    let mut locals = std::collections::HashMap::new();
    for name in names.iter().map(AsRef::as_ref) {
        *locals
            .entry(local_part(name).to_ascii_lowercase())
            .or_insert(0) += 1;
        if let Some((_, domain)) = name.split_once('@') {
            *domains.entry(domain.to_ascii_lowercase()).or_insert(0) += 1;
        }
    }
    names
        .iter()
        .map(AsRef::as_ref)
        .map(|name| {
            if let Some((local, domain)) = name.split_once('@')
                && !local.is_empty()
                && local.trim() == local
                && !domain.is_empty()
                && (names.len() == 1 || domains[&domain.to_ascii_lowercase()] > 1)
                && locals[&local.to_ascii_lowercase()] == 1
            {
                return local.to_owned();
            }
            name.to_owned()
        })
        .collect()
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let next = (row[j + 1] + 1)
                .min(row[j] + 1)
                .min(previous + usize::from(ca != *cb));
            previous = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

/// The account `input` names: an exact name (any case), then an exact email local part
/// (`amir2` for `amir2@sawmills.ai`), then a unique prefix of either. Never a guess: an
/// unknown or ambiguous name is an error that lists the accounts.
pub fn resolve<'a, S: AsRef<str>>(input: &str, names: &'a [S]) -> Result<&'a str> {
    let input = input.trim();
    let all: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
    let listed = all.join(", ");
    let pick = |hits: Vec<&'a str>| -> Result<Option<&'a str>> {
        match hits.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(*one)),
            many => bail!(
                "'{input}' matches more than one account: {}.\nTry: claudectl status",
                many.join(", ")
            ),
        }
    };
    let lower = input.to_ascii_lowercase();
    let matching = |test: &dyn Fn(&str) -> bool| -> Vec<&'a str> {
        names
            .iter()
            .map(AsRef::as_ref)
            .filter(|n| test(&n.to_ascii_lowercase()))
            .collect()
    };
    if let Some(found) = pick(matching(&|n| n == lower))? {
        return Ok(found);
    }
    if let Some(found) = pick(matching(&|n| local_part(n) == lower))? {
        return Ok(found);
    }
    if !lower.is_empty()
        && let Some(found) = pick(matching(&|n| n.starts_with(&lower)))?
    {
        return Ok(found);
    }
    // One clearly closest name (at most two edits away) is offered, never chosen.
    let mut close: Vec<(usize, &str)> = all
        .iter()
        .map(|n| {
            let n_lower = n.to_ascii_lowercase();
            (
                distance(&lower, local_part(&n_lower)).min(distance(&lower, &n_lower)),
                *n,
            )
        })
        .filter(|(d, _)| *d <= 2)
        .collect();
    close.sort();
    let hint = match close.as_slice() {
        [(d, name), rest @ ..] if rest.first().is_none_or(|(e, _)| e > d) => {
            format!("; did you mean {name}?")
        }
        _ => String::new(),
    };
    if all.is_empty() {
        bail!(
            "no account named '{input}': this machine has no accounts.\nTry: claudectl add <name>"
        );
    }
    bail!("no account named '{input}'{hint}\nAccounts: {listed}.\nTry: claudectl status")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fable_usage;
    use serde_json::Value;

    #[test]
    fn fable_reset_prefers_the_scoped_limit_then_falls_back_to_week() {
        let mut cache = fable_usage::captured();
        let data = &mut cache["data"];
        let check = |data: &Value, reset| {
            let usage = serde_json::from_value(data.clone()).unwrap();
            assert_eq!(
                state(&windows(&usage)),
                State::Limit {
                    window: "Fable",
                    resets_at: Some(reset)
                }
            );
            assert!(
                detail_rows(&usage, reset - 3_600)
                    .iter()
                    .any(|[name, used, time]| name == "Fable"
                        && used == "100%"
                        && time.starts_with("in 1h 0m ("))
            );
        };
        check(data, 1_797_346_800);
        // The captured resets fall in the same second. Move the overall reset to
        // the next day to distinguish the scoped time from the fallback.
        data["seven_day"]["resets_at"] = "2026-12-16T15:00:00Z".into();
        check(data, 1_797_346_800);
        fable_usage::scoped_limit(data)
            .as_object_mut()
            .unwrap()
            .remove("resets_at");
        check(data, 1_797_433_200);
    }
}

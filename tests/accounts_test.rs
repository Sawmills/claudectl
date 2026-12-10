//! The account model shared by `claudectl status`, `claudectl run` and the dashboard
//! (SAW-12677): name resolution, per-account state, and the best-account pick.
use claudectl::accounts::{self, Candidate, State, Window};

fn w(name: &'static str, used: f64, resets_at: Option<i64>) -> Window {
    Window {
        name,
        used: Some(used),
        resets_at,
    }
}
fn ready(name: &str, five: f64, week: f64, week_reset: i64) -> Candidate {
    Candidate {
        name: name.into(),
        windows: vec![w("5h", five, Some(100)), w("week", week, Some(week_reset))],
        fresh: true,
        billed: false,
    }
}

#[test]
fn a_name_resolves_by_exact_then_local_part_then_unique_prefix() {
    let names = [
        "amir@sawmills.ai",
        "amir2@sawmills.ai",
        "amir3@sawmills.ai",
        "work",
    ];
    assert_eq!(
        accounts::resolve("AMIR2@sawmills.ai", &names).unwrap(),
        "amir2@sawmills.ai"
    );
    assert_eq!(
        accounts::resolve("amir3", &names).unwrap(),
        "amir3@sawmills.ai"
    );
    // `amir` is the exact local part of one account, not a prefix of three.
    assert_eq!(
        accounts::resolve("amir", &names).unwrap(),
        "amir@sawmills.ai"
    );
    assert_eq!(accounts::resolve("wo", &names).unwrap(), "work");
}

#[test]
fn an_unknown_or_ambiguous_name_lists_the_accounts_and_the_next_command() {
    let names = ["amir2@sawmills.ai", "amir3@sawmills.ai"];
    let error = accounts::resolve("amir4", &names).unwrap_err().to_string();
    assert!(
        error.contains("amir2@sawmills.ai") && error.contains("amir3@sawmills.ai"),
        "{error}"
    );
    assert!(error.contains("Try: claudectl status"), "{error}");
    // One edit away: a suggestion.
    let error = accounts::resolve("amr2", &names).unwrap_err().to_string();
    assert!(error.contains("did you mean amir2@sawmills.ai?"), "{error}");
    // A prefix of two accounts is ambiguous, never a guess.
    let error = accounts::resolve("amir", &names).unwrap_err().to_string();
    assert!(error.contains("matches more than one account"), "{error}");
}

#[test]
fn short_names_drop_a_shared_domain_only() {
    let same = ["amir@sawmills.ai", "amir2@sawmills.ai"];
    assert_eq!(accounts::short_names(&same), ["amir", "amir2"]);
    let mixed = ["amir@sawmills.ai", "me@example.com"];
    assert_eq!(accounts::short_names(&mixed), mixed);
}

#[test]
fn mixed_aliases_keep_unambiguous_short_names_that_select_the_same_account() {
    let names = [
        "dev@example.org",
        "dev2@example.org",
        "dev-personal",
        "DEV@example.net",
        "local@example.org",
        "LOCAL",
    ];
    let short = accounts::short_names(&names);
    assert_eq!(
        short,
        [
            "dev@example.org",
            "dev2",
            "dev-personal",
            "DEV@example.net",
            "local@example.org",
            "LOCAL"
        ]
    );
    for (display, alias) in short.iter().zip(names) {
        assert_eq!(accounts::resolve(display, &names).unwrap(), alias);
    }
    assert!(accounts::resolve("dev", &names).is_err());
}

#[test]
fn a_full_window_is_a_limit_and_fable_counts() {
    assert_eq!(
        accounts::state(&[w("5h", 10.0, None), w("week", 20.0, None)]),
        State::Ready
    );
    assert_eq!(
        accounts::state(&[w("5h", 10.0, None), w("week", 85.0, Some(9))]),
        State::Low { window: "week" }
    );
    assert_eq!(
        accounts::state(&[
            w("5h", 0.0, None),
            w("week", 98.0, Some(9)),
            w("Fable", 100.0, None)
        ]),
        State::Limit {
            window: "Fable",
            resets_at: None
        }
    );
    assert_eq!(accounts::state(&[]), State::Unknown);
}

#[test]
fn best_spends_weekly_room_before_its_earlier_reset() {
    let rows = [
        ready("amir5", 26.0, 35.0, 143 * 3_600),
        ready("amir", 25.0, 62.0, 34 * 3_600),
    ];
    assert_eq!(
        accounts::best(&rows).map(|i| rows[i].name.as_str()),
        Some("amir")
    );
}

#[test]
fn automatic_selection_keeps_five_percent_weekly_headroom() {
    let rows = [
        ready("almost_empty", 1.0, 99.0, 3_600),
        ready("enough_room", 10.0, 40.0, 86_400),
    ];
    assert_eq!(accounts::best(&rows), Some(1));
    assert_eq!(accounts::best(&rows[..1]), None);
    assert_eq!(accounts::best(&[ready("boundary", 1.0, 95.0, 1)]), None);
    assert_eq!(accounts::best(&[ready("eligible", 1.0, 94.9, 1)]), Some(0));
}

#[test]
fn best_skips_limits_stale_and_billed_before_ranking_resets() {
    let mut fable_full = ready("amir4", 0.0, 10.0, 50);
    fable_full.windows.push(w("Fable", 100.0, None));
    let mut stale = ready("old", 0.0, 0.0, 10);
    stale.fresh = false;
    let mut billed = ready("billed", 0.0, 0.0, 10);
    billed.billed = true;
    let rows = vec![
        fable_full,
        stale,
        billed,
        ready("amir6", 0.0, 100.0, 16 * 3_600),
        ready("amir", 55.0, 76.0, 34 * 3_600),
        ready("amir2", 3.0, 1.0, 143 * 3_600),
    ];
    assert_eq!(
        accounts::best(&rows).map(|i| rows[i].name.as_str()),
        Some("amir")
    );
    let none = vec![ready("full", 100.0, 1.0, 1)];
    assert_eq!(accounts::best(&none), None);
}

#[test]
fn best_breaks_a_reset_hour_tie_by_weekly_room_not_session_room() {
    let tie = [
        ready("earlier_minute", 1.0, 62.0, 7_210),
        ready("more_weekly_room", 99.0, 35.0, 10_799),
    ];
    assert_eq!(
        accounts::best(&tie).map(|i| tie[i].name.as_str()),
        Some("more_weekly_room")
    );
}

#[test]
fn best_places_unknown_resets_after_every_known_reset() {
    let mut unknown = ready("unknown", 0.0, 1.0, 0);
    unknown.windows[1].resets_at = None;
    let rows = [unknown, ready("known", 10.0, 94.0, 143 * 3_600)];
    assert_eq!(
        accounts::best(&rows).map(|i| rows[i].name.as_str()),
        Some("known")
    );
}

#[test]
fn best_uses_weekly_room_when_all_reset_times_are_unknown() {
    let mut rows = [
        ready("busy_week", 1.0, 62.0, 0),
        ready("roomy_week", 99.0, 35.0, 0),
    ];
    for row in &mut rows {
        row.windows[1].resets_at = None;
    }
    assert_eq!(
        accounts::best(&rows).map(|i| rows[i].name.as_str()),
        Some("roomy_week")
    );
}

#[test]
fn an_unopened_five_hour_window_is_zero_when_weekly_usage_is_known() {
    for data in [
        serde_json::json!({"seven_day": {"utilization": 40.0}}),
        serde_json::json!({"five_hour": null, "seven_day": {"utilization": 40.0}}),
    ] {
        let usage = serde_json::from_value(data).unwrap();
        let windows = accounts::windows(&usage);
        assert_eq!(accounts::state(&windows), State::Ready);
        assert_eq!(windows[0].used, Some(0.0));
        assert_eq!(windows[0].resets_at, None);
        let candidates = [Candidate {
            name: "work".into(),
            windows,
            fresh: true,
            billed: false,
        }];
        assert_eq!(accounts::best(&candidates), Some(0));
    }
}

#[test]
fn missing_or_invalid_usage_is_not_an_unopened_window() {
    for data in [
        serde_json::json!({}),
        serde_json::json!({"seven_day": {}}),
        serde_json::json!({"seven_day": {"utilization": -1.0}}),
        serde_json::json!({"five_hour": {}, "seven_day": {"utilization": 40.0}}),
        serde_json::json!({"five_hour": {"utilization": -1.0}, "seven_day": {"utilization": 40.0}}),
        serde_json::json!({"five_hour": {"utilization": 0.0}}),
    ] {
        let usage = serde_json::from_value(data.clone()).unwrap();
        let windows = accounts::windows(&usage);
        assert_eq!(accounts::state(&windows), State::Unknown, "{data}");
        assert_eq!(
            accounts::best(&[Candidate {
                name: "work".into(),
                windows,
                fresh: true,
                billed: false,
            }]),
            None,
            "{data}"
        );
    }
}

#[test]
fn windows_come_from_a_usage_response_including_fable() {
    let usage: claudectl::api::UsageResponse = serde_json::from_value(serde_json::json!({
        "five_hour": {"utilization": 2.0, "resets_at": "2099-01-01T00:00:00Z"},
        "seven_day": {"utilization": 98.0, "resets_at": "2099-01-02T00:00:00Z"},
        "limits": [{"kind": "weekly_scoped", "percent": 100.0,
            "scope": {"model": {"id": null, "display_name": "Fable"}, "surface": null}}]
    }))
    .unwrap();
    let windows = accounts::windows(&usage);
    let names: Vec<_> = windows.iter().map(|w| w.name).collect();
    assert_eq!(names, ["5h", "week", "Fable"]);
    assert_eq!(windows[2].used, Some(100.0));
}

#[test]
fn reset_times_read_as_time_from_now_and_a_local_clock_time() {
    let now = 1_000_000;
    assert_eq!(accounts::until(now + 7 * 3_600 + 52 * 60, now), "in 7h 52m");
    assert_eq!(
        accounts::until(now + 2 * 86_400 + 4 * 3_600, now),
        "in 2d 4h"
    );
    assert_eq!(accounts::until(now + 30, now), "in 1m");
    assert_eq!(accounts::until(now - 5, now), "now");
}

#[test]
fn detail_rows_show_every_window_with_a_human_reset() {
    let usage: claudectl::api::UsageResponse = serde_json::from_value(serde_json::json!({
        "five_hour": {"utilization": 3.0, "resets_at": "1970-01-12T15:46:40Z"},
        "seven_day": {"utilization": 1.0},
        "limits": [{"kind": "weekly_scoped", "percent": 16.0,
            "scope": {"model": {"id": null, "display_name": "Fable"}, "surface": null}}]
    }))
    .unwrap();
    let rows = accounts::detail_rows(&usage, 1_000_000);
    assert_eq!(rows[0][0], "5h");
    assert_eq!(rows[0][1], "3%");
    // No raw RFC 3339 timestamp: time from now, then the clock time.
    assert!(rows[0][2].starts_with("in "), "{rows:?}");
    assert!(
        !rows[0][2].contains("+00:00") && !rows[0][2].contains(":00Z"),
        "{rows:?}"
    );
    assert_eq!(rows[1][2], "-");
    assert_eq!(rows[2], ["Fable", "16%", "-"]);
}

#[test]
fn a_missing_5h_or_week_figure_makes_the_whole_account_unknown() {
    let none = |name| Window {
        name,
        used: None,
        resets_at: None,
    };
    // Only model windows (a partial response): never ready, never picked.
    let partial = vec![none("5h"), none("week"), w("Fable", 1.0, None)];
    assert_eq!(accounts::state(&partial), State::Unknown);
    let no_week = vec![w("5h", 1.0, Some(100)), none("week")];
    assert_eq!(accounts::state(&no_week), State::Unknown);
    // A full window still wins: a known limit is not unknown.
    let limited = vec![w("5h", 100.0, Some(100)), none("week")];
    assert!(matches!(accounts::state(&limited), State::Limit { .. }));
    let candidates = [Candidate {
        name: "partial".into(),
        windows: partial,
        fresh: true,
        billed: false,
    }];
    assert_eq!(accounts::best(&candidates), None);
}

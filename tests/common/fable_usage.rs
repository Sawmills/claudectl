use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

pub(crate) fn captured() -> Value {
    serde_json::from_str(include_str!("../fixtures/fable-weekly-usage.json")).unwrap()
}

pub(crate) fn scoped_limit(data: &mut Value) -> &mut Value {
    data["limits"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|limit| {
            limit["kind"] == "weekly_scoped" && limit["scope"]["model"]["display_name"] == "Fable"
        })
        .expect("captured Fable weekly limit")
}

/// Put the captured observation just before a failed turn on the monitor's clock.
pub(crate) fn before_failure(failed_at: DateTime<Utc>) -> Value {
    let mut cache = captured();
    cache["observed_at"] = (failed_at.timestamp_millis() - 1_000).into();
    cache["next_retry_at"] = (failed_at.timestamp_millis() + 300_000).into();
    scoped_limit(&mut cache["data"])["resets_at"] =
        (failed_at + Duration::hours(1)).to_rfc3339().into();
    cache
}

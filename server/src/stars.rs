// Anonymous analytics on which events attendees star.
//
// Whenever a synced schedule changes, we record one Analytics Engine data point holding a snapshot
// of the whole schedule: the environment, an anonymous schedule ID, the sorted list of starred
// event IDs, and the cause of the change. It deliberately holds nothing that identifies the
// attendee: no sync code, no IP address, no user agent, and no other request metadata.
//
// The schedule ID lets us follow each attendee's schedule over time. That's what makes it possible
// to see which events people star together, and to ask what was starred when each event started
// (attendees often unstar events after attending them, or clear their schedule after the con).
// It's a keyed hash of the sync code rather than the code itself, for two reasons:
//
// 1. The sync code is a bearer secret. Anyone who knows it can read and overwrite the schedule.
// 2. Sync codes appear in request URLs, which end up in the Workers logs. Without the key, a
//    schedule ID can't be matched up with those requests.
//
// We record whole snapshots rather than one data point per starred or unstarred event because
// Analytics Engine samples at write time when data points arrive too quickly for one index, and a
// burst of per-event writes gets sampled even for a single schedule. Losing a per-event change
// corrupts the schedule's state from then on, whereas a lost snapshot is corrected by the next one.
// The individual changes can still be recovered by diffing consecutive snapshots.
//
// The schedule ID is the data point's index, so that sampling is spread evenly across schedules
// rather than hitting a whole busy con at once.
//
// We used to track this through Umami, but Umami ties every event to the visitor's session, which
// would let it reconstruct individual schedules alongside the visitor's device and location.

use std::collections::BTreeSet;

use secrecy::{ExposeSecret, SecretSlice};
use worker::{AnalyticsEngineDataPointBuilder, AnalyticsEngineDataset};

use crate::{
    env::{EnvName, SyncCode},
    log,
};

#[derive(Debug, Clone)]
pub struct StarAnalyticsKey(SecretSlice<u8>);

impl From<Vec<u8>> for StarAnalyticsKey {
    fn from(bytes: Vec<u8>) -> Self {
        Self(SecretSlice::from(bytes))
    }
}

// How many bytes of the keyed hash to keep. 128 bits is plenty to avoid collisions.
const SCHEDULE_ID_BYTES: usize = 16;

// An anonymous, stable identifier for a synced schedule. See the comment at the top of this module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleId(String);

impl ScheduleId {
    pub fn new(key: StarAnalyticsKey, env_name: &EnvName, sync_code: &SyncCode) -> Self {
        let hash = blake3::keyed_hash(
            key.0
                .expose_secret()
                .try_into()
                .expect("we should have already checked the key length"),
            format!("{env_name}:{sync_code}").as_bytes(),
        );

        let hex = hash.as_bytes()[..SCHEDULE_ID_BYTES]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();

        Self(hex)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// The version of the snapshot data point layout, stored in `double2`. Bump it if the layout
// changes, so the export can tell the formats apart. Data points from before snapshots have no
// `double2`, which Analytics Engine reads as 0.
const SNAPSHOT_VERSION: u32 = 1;

// Analytics Engine accepts at most this many bytes of blobs per data point, across all blobs.
const MAX_BLOB_BYTES: usize = 16 * 1024;

// Why a schedule changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    // The attendee's device pushed a new version of their schedule.
    Update,
    // A device abandoned its sync code (usually to join another device's sync link), so the
    // schedule stored under that code was deleted. Recorded as an empty snapshot.
    Discard,
}

impl Cause {
    fn as_str(self) -> &'static str {
        match self {
            Cause::Update => "update",
            Cause::Discard => "discard",
        }
    }
}

// The most rows the snapshots dump returns per page.
pub const MAX_SNAPSHOTS_PAGE: u32 = 10_000;

// Whether an environment name is safe to put inside a SQL string literal. Environment names come
// from the URL and aren't otherwise validated, and the Analytics Engine SQL API has no
// parameterized queries.
fn is_sql_safe(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

// The query for one page of an environment's raw schedule snapshots, oldest first.
pub fn snapshots_query(
    dataset: &str,
    env_name: &EnvName,
    limit: u32,
    offset: u32,
) -> anyhow::Result<String> {
    let env = env_name.to_string();

    if !is_sql_safe(&env) {
        anyhow::bail!("Environment name `{env}` is not safe to use in a query.");
    }

    let limit = limit.min(MAX_SNAPSHOTS_PAGE);

    Ok(format!(
        "SELECT toUnixTimestamp(timestamp) AS ts, index1 AS schedule, blob2 AS cause, \
         blob3 AS events, double1 AS size, _sample_interval AS sample_interval \
         FROM {dataset} WHERE blob1 = '{env}' AND double2 = {SNAPSHOT_VERSION} \
         ORDER BY ts, schedule \
         LIMIT {limit} OFFSET {offset}"
    ))
}

// A schedule's event IDs, sorted and without duplicates, so two schedules can be compared
// regardless of order.
pub fn normalize(schedule: &[String]) -> Vec<&str> {
    schedule
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

// Join event IDs with commas, stopping at an ID boundary before exceeding `budget` bytes. Returns
// the joined IDs and whether any were left out.
fn encode_events(events: &[&str], budget: usize) -> (String, bool) {
    let mut encoded = String::new();

    for (i, id) in events.iter().enumerate() {
        let separator = if i == 0 { 0 } else { 1 };

        if encoded.len() + separator + id.len() > budget {
            return (encoded, true);
        }

        if separator == 1 {
            encoded.push(',');
        }

        encoded.push_str(id);
    }

    (encoded, false)
}

// Record a snapshot of a schedule. `events` should already be normalized. This is best-effort:
// failures are logged, never returned, so analytics can't break saving a schedule.
//
// This is deliberately synchronous, so the JS values the data point is built from are never held
// across an `.await`.
pub fn record_snapshot(
    dataset: &AnalyticsEngineDataset,
    env_name: &EnvName,
    schedule_id: &ScheduleId,
    events: &[&str],
    cause: Cause,
) {
    let env = env_name.to_string();
    let cause = cause.as_str();

    let budget = MAX_BLOB_BYTES.saturating_sub(env.len() + cause.len());
    let (encoded, truncated) = encode_events(events, budget);

    if truncated {
        log::warn(log::Message {
            id: log::Id::StarAnalyticsTruncated,
            env: env_name.into(),
            msg: &format!(
                "Truncated a schedule snapshot of {} events to fit in {MAX_BLOB_BYTES} bytes.",
                events.len()
            ),
        });
    }

    let point = AnalyticsEngineDataPointBuilder::new()
        .indexes([schedule_id.as_str()])
        .add_blob(env.as_str())
        .add_blob(cause)
        .add_blob(encoded.as_str())
        .add_double(events.len() as f64)
        .add_double(f64::from(SNAPSHOT_VERSION))
        .build();

    if let Err(err) = dataset.write_data_point(&point) {
        log::warn(log::Message {
            id: log::Id::StarAnalyticsWriteFailed,
            env: env_name.into(),
            msg: &format!("Failed writing star analytics: {err}"),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    fn key() -> StarAnalyticsKey {
        StarAnalyticsKey::from(KEY.to_vec())
    }

    fn sync_code(code: &str) -> SyncCode {
        SyncCode::try_from(code.to_string()).unwrap()
    }

    fn env(name: &str) -> EnvName {
        EnvName::from(name.to_string())
    }

    #[test]
    fn schedule_id_is_stable() {
        let a = ScheduleId::new(key(), &env("mycon"), &sync_code("abc123"));
        let b = ScheduleId::new(key(), &env("mycon"), &sync_code("abc123"));

        assert_eq!(a, b);
        assert_eq!(a.as_str().len(), SCHEDULE_ID_BYTES * 2);
        assert!(a.as_str().bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn schedule_id_differs_by_code_env_and_key() {
        let base = ScheduleId::new(key(), &env("mycon"), &sync_code("abc123"));

        assert_ne!(
            base,
            ScheduleId::new(key(), &env("mycon"), &sync_code("abc124"))
        );
        assert_ne!(
            base,
            ScheduleId::new(key(), &env("othercon"), &sync_code("abc123"))
        );
        assert_ne!(
            base,
            ScheduleId::new(
                StarAnalyticsKey::from(vec![8; 32]),
                &env("mycon"),
                &sync_code("abc123")
            )
        );
    }

    #[test]
    fn schedule_id_does_not_contain_the_sync_code() {
        let id = ScheduleId::new(key(), &env("mycon"), &sync_code("abc123"));

        assert!(!id.as_str().contains("abc123"));
    }

    fn schedule(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn snapshots_query_filters_by_env_and_version_and_pages() {
        let query = snapshots_query("stars_test", &env("my-con2026"), 500, 1000).unwrap();

        assert!(query.contains("FROM stars_test WHERE blob1 = 'my-con2026' AND double2 = 1"));
        assert!(query.ends_with("LIMIT 500 OFFSET 1000"));
    }

    #[test]
    fn snapshots_query_caps_the_page_size() {
        let query = snapshots_query("stars_test", &env("mycon"), 1_000_000, 0).unwrap();

        assert!(query.ends_with(&format!("LIMIT {MAX_SNAPSHOTS_PAGE} OFFSET 0")));
    }

    #[test]
    fn snapshots_query_rejects_unsafe_env_names() {
        for name in [
            "",
            "my'con",
            "mycon' OR '1'='1",
            "MyCon",
            "my con",
            "my_con",
        ] {
            assert!(
                snapshots_query("stars_test", &env(name), 10, 0).is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn normalize_sorts_and_dedupes() {
        let events = schedule(&["c", "a", "b", "a"]);

        assert_eq!(normalize(&events), vec!["a", "b", "c"]);
    }

    #[test]
    fn normalize_ignores_reordering() {
        let a = schedule(&["a", "b", "c"]);
        let b = schedule(&["c", "a", "b"]);

        assert_eq!(normalize(&a), normalize(&b));
    }

    #[test]
    fn encode_joins_with_commas() {
        assert_eq!(
            encode_events(&["1", "22", "333"], 100),
            ("1,22,333".to_string(), false)
        );
    }

    #[test]
    fn encode_empty_is_empty() {
        assert_eq!(encode_events(&[], 100), (String::new(), false));
    }

    #[test]
    fn encode_fits_exactly() {
        assert_eq!(
            encode_events(&["1", "22", "333"], 8),
            ("1,22,333".to_string(), false)
        );
    }

    #[test]
    fn encode_truncates_at_an_id_boundary() {
        assert_eq!(
            encode_events(&["1", "22", "333"], 7),
            ("1,22".to_string(), true)
        );
        assert_eq!(encode_events(&["1", "22", "333"], 0), (String::new(), true));
    }

    #[test]
    fn encode_largest_schedule_fits_within_the_blob_limit() {
        let ids: Vec<String> = (0..2000).map(|i| format!("{i:08}")).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let budget = MAX_BLOB_BYTES - "some-env".len() - "update".len();

        let (encoded, truncated) = encode_events(&ids, budget);

        assert!(truncated);
        assert!(encoded.len() <= budget);
        assert!(encoded.split(',').all(|id| id.len() == 8));
    }
}

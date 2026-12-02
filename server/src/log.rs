use std::fmt;

use serde::Serialize;
use worker::web_sys;

use crate::env::{EnvId, EnvName};

#[derive(Debug, Clone)]
pub enum EnvRef<'a> {
    Name(&'a EnvName),
    Id(&'a EnvId),
    Global,
}

impl Serialize for EnvRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            EnvRef::Name(name) => serializer.serialize_str(&format!("env/{}", name)),
            EnvRef::Id(id) => serializer.serialize_str(&format!("app/{}", id)),
            EnvRef::Global => serializer.serialize_str("global"),
        }
    }
}

impl<'a> From<&'a EnvName> for EnvRef<'a> {
    fn from(name: &'a EnvName) -> Self {
        EnvRef::Name(name)
    }
}

impl<'a> From<&'a EnvId> for EnvRef<'a> {
    fn from(id: &'a EnvId) -> Self {
        EnvRef::Id(id)
    }
}

#[derive(Debug, Clone, Serialize)]
pub enum Env {
    Name(EnvName),
    Id(EnvId),
    #[allow(dead_code)]
    Global,
}

impl From<EnvName> for Env {
    fn from(name: EnvName) -> Self {
        Env::Name(name)
    }
}

impl From<EnvId> for Env {
    fn from(id: EnvId) -> Self {
        Env::Id(id)
    }
}

impl<'a> From<&'a Env> for EnvRef<'a> {
    fn from(env: &'a Env) -> Self {
        match env {
            Env::Name(name) => EnvRef::Name(name),
            Env::Id(id) => EnvRef::Id(id),
            Env::Global => EnvRef::Global,
        }
    }
}

// Generates `Id`, along with `Id::as_str` and `Id::ALL`, from one list of variants and the strings
// they're logged as.
macro_rules! ids {
    ($($variant:ident => $id:literal,)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Id {
            $($variant,)*
        }

        impl Id {
            #[allow(dead_code)]
            pub const ALL: &[Id] = &[$(Id::$variant,)*];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Id::$variant => $id,)*
                }
            }
        }
    };
}

// Log IDs form a hierarchy, so that every event can be counted by exactly one ID.
//
// A specific ID is a generic ID, a `/`, and a cause or detail, like `refresh-failed/timeout`.
// Logging a specific ID always means the generic one (`refresh-failed`) is logged for the same
// event too, by the same code path. So count events by the generic ID, and use the specific ones to
// break them down. A specific ID can itself be the generic for a more specific one.
//
// For a generic ID that records a failure, exactly one specific ID is logged per event, so the
// causes add up to the total. Other specific IDs are extra detail, and may overlap or be absent.
//
// An ID without a `/` that has no specific IDs under it stands on its own.
ids! {
    AnnouncementCacheRefreshFailed => "announcement-cache-refresh-failed",
    ConfigVapidKeyInvalid => "config-vapid-key-invalid",

    // A fetch from NocoDB by the refresh coordinator. Each one that's started ends in exactly one
    // of succeeded, superseded or failed.
    CoordinatorFetchStarted => "coordinator-fetch-started",
    CoordinatorFetchSucceeded => "coordinator-fetch-succeeded",
    CoordinatorFetchSucceededPersistentCacheWriteFailed => "coordinator-fetch-succeeded/persistent-cache-write-failed",
    CoordinatorFetchSuperseded => "coordinator-fetch-superseded",
    CoordinatorFetchFailed => "coordinator-fetch-failed",
    CoordinatorFetchFailedNoco => "coordinator-fetch-failed/noco",
    CoordinatorFetchFailedTimeout => "coordinator-fetch-failed/timeout",

    EdgeCacheClaim => "edge-cache-claim",
    EdgeCacheClaimFailed => "edge-cache-claim-failed",
    EdgeCacheMarkFreshnessFailed => "edge-cache-mark-freshness-failed",
    EdgeCachePurgeFailed => "edge-cache-purge-failed",
    EdgeCacheWriteFailed => "edge-cache-write-failed",
    EdgeCacheWriteFailedDataHeaders => "edge-cache-write-failed/data-headers",
    EdgeCacheWriteFailedPut => "edge-cache-write-failed/put",

    HttpRequest => "http-request",
    HttpRequestRetry => "http-request/retry",

    NocoBaseCreated => "noco-base-created",
    NocoBaseDeleted => "noco-base-deleted",
    NocoBaseNotFound => "noco-base-not-found",
    NocoBaseUserAdded => "noco-base-user-added",
    NocoColumnCreated => "noco-column-created",
    NocoColumnDeleted => "noco-column-deleted",
    NocoColumnEdited => "noco-column-edited",
    NocoHookCreated => "noco-hook-created",
    NocoHookDeleted => "noco-hook-deleted",
    NocoTableCreated => "noco-table-created",
    NocoTableDeleted => "noco-table-deleted",
    NocoViewCreated => "noco-view-created",
    NocoViewLocked => "noco-view-locked",

    PersistentCacheClearTableIdsFailed => "persistent-cache-clear-table-ids-failed",
    PersistentCacheHit => "persistent-cache-hit",
    PersistentCacheReadFailed => "persistent-cache-read-failed",
    PersistentCacheReadTableIdsFailed => "persistent-cache-read-table-ids-failed",
    PersistentCacheWriteBaseIdFailed => "persistent-cache-write-base-id-failed",

    PushQueueNoVapidKey => "push-queue-no-vapid-key",
    PushSubscriptionDeleteFailed => "push-subscription-delete-failed",
    PushSubscriptionDeliveryFailed => "push-subscription-delivery-failed",
    PushSubscriptionDeliveryFailedReadSubscription => "push-subscription-delivery-failed/read-subscription",
    PushSubscriptionDeliveryFailedSend => "push-subscription-delivery-failed/send",
    PushSubscriptionDeliveryFailedStatus => "push-subscription-delivery-failed/status",

    // Decisions not to start a refresh at all. These aren't refreshes, so they aren't counted
    // under any of the outcomes below.
    RefreshAlreadyInFlight => "refresh-already-in-flight",
    RefreshInBackoff => "refresh-in-backoff",

    // A refresh of a data endpoint by an isolate, from the edge cache, the persistent cache, or
    // the cold path. Each one ends in exactly one of succeeded, failed or skipped.
    RefreshSucceeded => "refresh-succeeded",
    // Exactly one of these four is logged per successful refresh, for what it did with the data.
    RefreshSucceededEdgeCacheWrite => "refresh-succeeded/edge-cache-write",
    RefreshSucceededEdgeCacheRestamp => "refresh-succeeded/edge-cache-restamp",
    RefreshSucceededEdgeCacheRestampSkipped => "refresh-succeeded/edge-cache-restamp-skipped",
    RefreshSucceededEdgeCacheRestampFailed => "refresh-succeeded/edge-cache-restamp-failed",
    RefreshSucceededPersistentCacheWriteFailed => "refresh-succeeded/persistent-cache-write-failed",
    RefreshSucceededRecovered => "refresh-succeeded/recovered",
    RefreshFailed => "refresh-failed",
    RefreshFailedCoordinatorError => "refresh-failed/coordinator-error",
    RefreshFailedCoordinatorUnreachable => "refresh-failed/coordinator-unreachable",
    RefreshFailedGetApi => "refresh-failed/get-api",
    RefreshFailedGetTableIds => "refresh-failed/get-table-ids",
    RefreshFailedSetup => "refresh-failed/setup",
    RefreshFailedTimeout => "refresh-failed/timeout",
    RefreshFailedUnexpectedNotModified => "refresh-failed/unexpected-not-modified",
    RefreshSkipped => "refresh-skipped",
    RefreshSkippedClaimed => "refresh-skipped/claimed",
    RefreshSkippedRefreshedSince => "refresh-skipped/refreshed-since",

    // An error response, from any route.
    RequestFailed => "request-failed",
    RequestFailedDeleteBase => "request-failed/delete-base",
    RequestFailedNocoMigration => "request-failed/noco-migration",
    RequestFailedRefreshBlockedByBackoff => "request-failed/refresh-blocked-by-backoff",

    StarAnalyticsReadFailed => "star-analytics-read-failed",
    StarAnalyticsTruncated => "star-analytics-truncated",
    StarAnalyticsWriteFailed => "star-analytics-write-failed",
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Id {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Debug, Serialize)]
pub struct Message<'a> {
    pub id: Id,
    pub env: EnvRef<'a>,
    pub msg: &'a str,
}

pub fn log<T: Serialize>(value: T) {
    let ser = serde_wasm_bindgen::Serializer::json_compatible();
    if let Ok(js) = value.serialize(&ser) {
        web_sys::console::log_1(&js);
    }
}

pub fn warn<T: Serialize>(value: T) {
    let ser = serde_wasm_bindgen::Serializer::json_compatible();
    if let Ok(js) = value.serialize(&ser) {
        web_sys::console::warn_1(&js);
    }
}

pub fn error<T: Serialize>(value: T) {
    let ser = serde_wasm_bindgen::Serializer::json_compatible();
    if let Ok(js) = value.serialize(&ser) {
        web_sys::console::error_1(&js);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn ids_are_unique() {
        let mut seen = HashSet::new();

        for id in Id::ALL {
            assert!(seen.insert(id.as_str()), "`{id}` is used twice");
        }
    }

    #[test]
    fn ids_are_kebab_case_segments() {
        for id in Id::ALL {
            for segment in id.as_str().split('/') {
                assert!(!segment.is_empty(), "`{id}` has an empty segment");
                assert!(
                    segment
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                    "`{id}` isn't kebab-case"
                );
                assert!(
                    !segment.starts_with('-') && !segment.ends_with('-'),
                    "`{id}` has a stray hyphen"
                );
            }
        }
    }

    #[test]
    fn specific_ids_have_a_generic_id() {
        let ids: HashSet<_> = Id::ALL.iter().map(|id| id.as_str()).collect();

        for id in Id::ALL {
            if let Some((generic, _)) = id.as_str().rsplit_once('/') {
                assert!(
                    ids.contains(generic),
                    "`{id}` has no generic ID `{generic}`"
                );
            }
        }
    }
}

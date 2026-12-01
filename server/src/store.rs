use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::{
    body::Body,
    http::{self, Uri},
    response::IntoResponse,
};
use futures::future::{Either, FutureExt, LocalBoxFuture, select};
use rand::Rng;
use serde::{Serialize, de::IgnoredAny};
use worker::kv::KvStore;
use worker::{Cache, Context, Delay, ObjectNamespace};

use crate::api::{DataResponseEnvelope, Freshness, PostBackupKind};
use crate::cache::{
    EtagJson, claim_data_cdn_cache_refresh, put_data_cdn_cache, restamp_data_cdn_cache,
};
use crate::coordinator::{self, Endpoint, Fetched};
use crate::env::{Config, EnvId, EnvName};
use crate::error::Error;
use crate::log;
use crate::neon::BackupSnapshot;
use crate::noco::{self, BaseId, ExistingMigrationState, MigrationState, TableIds};
use crate::router::AppState;
use crate::{cf, config, kv, url};
use crate::{
    neon::Client as NeonClient,
    noco::Client as NocoClient,
    sql::{Client as DbClient, ConnectionConfig as DbConnectionConfig},
};

/// Per-endpoint bookkeeping for background refreshes, scoped to this isolate and keyed by the edge
/// cache URL. It does two jobs:
///
/// 1. **Stampede protection.** If a refresh is already in flight for a key, we do not spawn
///    another. Otherwise every request arriving in the window after the edge cache expires would
///    start one.
///
/// 2. **Backoff.** When a refresh fails, we record a cooldown before another may be attempted,
///    growing exponentially with consecutive failures. Without this, a fast-failing upstream gets
///    re-attempted at request arrival rate.
///
/// This only works **within this isolate**, and under heavy load, Cloudflare runs a great many of
/// them. Each one refreshing on its own was enough to knock NocoDB over in load testing, so a
/// refresh doesn't go to NocoDB directly; it goes to the refresh coordinator (see `coordinator`),
/// which fetches at most once per TTL for every isolate in every datacenter, and has its own
/// backoff covering all of them. What's left here limits each isolate to one call to the
/// coordinator at a time, and backs it off when the coordinator says NocoDB is failing.
///
/// Workers isolates are inherently single-threaded, so the Mutex never actually contends; it's
/// only needed to satisfy Send/Sync bounds.
static REFRESH_STATE: OnceLock<Mutex<HashMap<RefreshStateKey, RefreshState>>> = OnceLock::new();

fn refresh_state() -> &'static Mutex<HashMap<RefreshStateKey, RefreshState>> {
    REFRESH_STATE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RefreshStateKey(Uri);

impl RefreshStateKey {
    fn new(uri: Uri) -> Self {
        Self(uri)
    }
}

impl fmt::Display for RefreshStateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Default)]
struct RefreshState {
    // Whether a background refresh for this key is currently running.
    in_flight: bool,

    // How many times in a row the refresh has failed. Reset on success.
    consecutive_failures: u32,

    // Wall-clock milliseconds before which no new refresh may be attempted.
    next_attempt_at_ms: i64,
}

// The cooldown imposed after a single failed refresh. Each consecutive failure doubles it.
const BASE_BACKOFF: Duration = Duration::from_secs(1);

// The ceiling on the cooldown, so that even a long outage still gets probed periodically and the
// system recovers on its own once NocoDB comes back.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

// How long a background refresh may run before we abandon it and count it as a failure. Generous,
// because a NocoDB instance waking from suspend is legitimately slow; the point is only to stop a
// hung fetch from holding the in-flight guard indefinitely.
//
// This is a little longer than the coordinator's own timeout on NocoDB, so a slow fetch times out
// there, where its backoff covers every isolate, rather than here.
fn refresh_timeout() -> Duration {
    config::noco_fetch_timeout() + Duration::from_secs(5)
}

// What to do about refreshing a given cache key *right now*.
//
// Note that this is a separate question from how to classify the freshness of the response we're
// about to serve, and the two must not be conflated. Whether to spawn a refresh depends on what
// happens to be happening this instant; whether the client should check back depends on whether
// upstream is healthy at all. When NocoDB is down, a refresh is often in flight — but it's a
// doomed probe, not an imminent update, and there is nothing for the client to come back for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshAction {
    // Nothing is running and we're not in cooldown: spawn a refresh.
    Spawn,

    // A refresh is already running; don't spawn a second one.
    AlreadyInFlight,

    // Upstream is in cooldown after repeated failures; don't attempt one.
    InBackoff { remaining_ms: i64 },
}

// Wall-clock milliseconds. Not monotonic, but Workers freezes the clock within a request and only
// advances it after I/O, and every decision point here follows a network await, so it advances
// when we need it to.
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// How long to wait before attempting another refresh, after `consecutive_failures` failures in a
// row. Doubles per failure up to `MAX_BACKOFF`, with equal jitter (half the delay fixed, half
// random) so isolates that failed at the same moment don't all retry in lockstep.
pub(crate) fn backoff_delay(consecutive_failures: u32) -> Duration {
    // Capping the exponent keeps the multiplication well clear of overflow; anything past a few
    // failures is clamped to `MAX_BACKOFF` regardless.
    let exponent = consecutive_failures.saturating_sub(1).min(16);
    let scaled = (BASE_BACKOFF * 2u32.saturating_pow(exponent)).min(MAX_BACKOFF);
    let half = scaled / 2;

    half + half.mul_f64(rand::thread_rng().gen_range(0.0..1.0))
}

// Decide whether to spawn a background refresh for `key`, marking it in flight if so, and classify
// how current the data we're about to serve from the persistent cache is. The caller must call
// `finish_refresh` when the refresh completes, but only if this returned `RefreshAction::Spawn`.
fn try_begin_refresh(key: RefreshStateKey) -> (RefreshAction, Freshness) {
    let mut state = refresh_state().lock().unwrap();
    let entry = state.entry(key).or_default();

    // Freshness comes off the failure count, *not* off the action below. See `freshness`.
    let freshness = freshness(entry);

    if entry.in_flight {
        return (RefreshAction::AlreadyInFlight, freshness);
    }

    let remaining_ms = entry.next_attempt_at_ms - now_ms();

    if remaining_ms > 0 {
        return (RefreshAction::InBackoff { remaining_ms }, freshness);
    }

    entry.in_flight = true;

    (RefreshAction::Spawn, freshness)
}

// How current the data we're serving is, given that it's due for a refresh.
//
// Any recorded failure means upstream is unhealthy, and telling the client to check back would
// only add to the load keeping it down — regardless of whether we happen to have a probe in flight
// at this instant. Before the first failure we have no evidence of trouble, so `Stale` is the
// honest answer.
fn freshness(entry: &RefreshState) -> Freshness {
    if entry.consecutive_failures > 0 {
        Freshness::Backoff
    } else {
        Freshness::Stale
    }
}

// Classify an edge cache hit that's due for a refresh, when another isolate has already claimed it
// (see `cache::claim_data_cdn_cache_refresh`), so there's nothing for us to start. Classified the
// same way as if we'd started it ourselves.
pub fn claimed_refresh_freshness(uri: Uri) -> Freshness {
    let state = refresh_state().lock().unwrap();

    state
        .get(&RefreshStateKey::new(uri))
        .map_or(Freshness::Stale, freshness)
}

// Clear the in-flight flag for a refresh that didn't go ahead after all, because someone else had
// it covered. That's neither a success nor a failure, so the cooldown stays as it was. Whatever
// decided to skip it has already logged why, under `refresh-skipped/`.
fn abandon_refresh(key: &RefreshStateKey, env: log::EnvRef<'_>) {
    log::log(log::Message {
        id: log::Id::RefreshSkipped,
        env,
        msg: &format!("Refresh for `{}` skipped.", key),
    });

    let mut state = refresh_state().lock().unwrap();

    let Some(entry) = state.get_mut(key) else {
        return;
    };

    entry.in_flight = false;

    // As on success, a key with no failures on record needs no state.
    if entry.consecutive_failures == 0 {
        state.remove(key);
    }
}

// How much of the cooldown for `key` is left, if it's currently in one. Used on the blocking path,
// where there's no cached value to fall back on: if upstream is in cooldown, there's no point
// making the caller wait on a request we expect to fail.
fn backoff_remaining_ms(key: &RefreshStateKey) -> Option<i64> {
    let state = refresh_state().lock().unwrap();
    let entry = state.get(key)?;
    let remaining_ms = entry.next_attempt_at_ms - now_ms();

    (remaining_ms > 0).then_some(remaining_ms)
}

// Record the outcome of an upstream fetch, clearing the in-flight flag and either resetting or
// extending the cooldown. Used by both the background refresh and the blocking cold-cache path;
// the latter never sets the in-flight flag, but clearing it again is harmless.
//
// This logs `refresh-succeeded` or `refresh-failed`, once per refresh. A failed refresh has already
// logged its cause under `refresh-failed/` by the time it gets here.
fn finish_refresh(succeeded: bool, key: &RefreshStateKey, env: log::EnvRef<'_>) {
    let mut state = refresh_state().lock().unwrap();
    let entry = state.entry(key.clone()).or_default();

    entry.in_flight = false;

    if succeeded {
        let recovered_from = entry.consecutive_failures;

        // A healthy key needs no state, and dropping it bounds the size of the map.
        state.remove(key);

        log::log(log::Message {
            id: log::Id::RefreshSucceeded,
            env: env.clone(),
            msg: &format!("Refresh for `{}` succeeded.", key),
        });

        if recovered_from > 0 {
            log::log(log::Message {
                id: log::Id::RefreshSucceededRecovered,
                env,
                msg: &format!(
                    "Refresh for `{}` recovered after {} consecutive failures.",
                    key, recovered_from,
                ),
            });
        }

        return;
    }

    entry.consecutive_failures += 1;

    let delay = backoff_delay(entry.consecutive_failures);
    entry.next_attempt_at_ms = now_ms() + delay.as_millis() as i64;

    log::warn(log::Message {
        id: log::Id::RefreshFailed,
        env,
        msg: &format!(
            "Refresh for `{}` failed ({} consecutive). Backing off for {}ms.",
            key,
            entry.consecutive_failures,
            delay.as_millis(),
        ),
    });
}

// Returned by `with_timeout` when the request didn't finish in time. Kept distinct from whatever the
// request itself returns, so callers can tell a timeout apart from a request that failed.
#[derive(Debug)]
pub(crate) struct TimedOut;

// Run an upstream request, giving up after `timeout`. Dropping the losing future cancels the
// in-flight `fetch`, and `Delay` cancels its timer when dropped, so neither leaks.
pub(crate) async fn with_timeout<F>(timeout: Duration, request: F) -> Result<F::Output, TimedOut>
where
    F: Future,
{
    let request = pin!(request);
    let delay = pin!(Delay::from(timeout));

    match select(request, delay).await {
        Either::Left((value, _)) => Ok(value),
        Either::Right(((), _)) => Err(TimedOut),
    }
}

// How a background refresh turned out.
enum RefreshOutcome<T> {
    // We have the latest data, along with a future that writes it to the caches.
    Fetched(T, CacheWrite),

    // The refresh failed, and has already logged why.
    Failed,

    // The refresh didn't go ahead, because another isolate had it covered.
    Skipped,
}

impl<T> From<Option<(T, CacheWrite)>> for RefreshOutcome<T> {
    fn from(value: Option<(T, CacheWrite)>) -> Self {
        match value {
            Some((value, write_cache)) => Self::Fetched(value, write_cache),
            None => Self::Failed,
        }
    }
}

async fn with_refresh_timeout<F, T>(
    request: F,
    key: &RefreshStateKey,
    env: log::EnvRef<'_>,
) -> RefreshOutcome<T>
where
    F: Future<Output = RefreshOutcome<T>>,
{
    let timeout = refresh_timeout();

    match with_timeout(timeout, request).await {
        Ok(outcome) => outcome,
        Err(TimedOut) => {
            log::warn(log::Message {
                id: log::Id::RefreshFailedTimeout,
                env,
                msg: &format!(
                    "Refresh for `{}` timed out after {}ms.",
                    key,
                    timeout.as_millis(),
                ),
            });

            RefreshOutcome::Failed
        }
    }
}

// Writes freshly fetched data to both the persistent cache and the edge cache.
pub type CacheWrite = LocalBoxFuture<'static, ()>;

// Run a refresh in the background, write the result to both caches, and record the outcome. Only
// call this after `try_begin_refresh` returned `RefreshAction::Spawn` for `key`.
//
// The in-flight flag stays set until the caches have been written, not just until NocoDB answers.
// Clearing it any sooner would let a request arriving in between, which still sees the old edge
// cache entry, spawn a second refresh.
//
// The refresh starts after `delay` (see `refresh_ahead`). The timeout only starts counting after
// it, so that a long wait doesn't eat into the time the refresh itself gets.
fn spawn_refresh<T, R>(
    ctx: &Context,
    refresh: R,
    key: RefreshStateKey,
    env: log::Env,
    delay: Duration,
) where
    T: 'static,
    R: Future<Output = RefreshOutcome<T>> + 'static,
{
    ctx.wait_until(async move {
        if !delay.is_zero() {
            Delay::from(delay).await;
        }

        match with_refresh_timeout(refresh, &key, (&env).into()).await {
            RefreshOutcome::Fetched(_, write_cache) => {
                write_cache.await;
                finish_refresh(true, &key, (&env).into());
            }
            RefreshOutcome::Failed => finish_refresh(false, &key, (&env).into()),
            RefreshOutcome::Skipped => abandon_refresh(&key, (&env).into()),
        }
    });
}

// How long a refresh-ahead waits before claiming the refresh (see `refresh_ahead`), at most: this
// fraction of the environment's cache TTL, within the bounds below. A refresh from the persistent
// cache, on an edge cache miss, waits the same way (see `get_data!`).
//
// Hits on an entry that's just fallen due tend to arrive together, especially when clients are all
// reacting to the same thing, like a push notification. If they all checked for a claim at once,
// none of them would find one, and they'd all call the refresh coordinator. Waiting a random moment
// first spreads those checks out, so that once the first claim lands, the rest find it.
//
// A claim takes about 400ms to show up for other isolates, and every isolate whose wait runs out
// before then calls the coordinator too. In load testing with 10k users, a fixed 500ms wait meant
// around 250 isolates per entry per refresh, and 150 coordinator calls in a burst of a few hundred
// milliseconds. Ten times the users would put that past what one Durable Object can take.
//
// Two things keep those calls down. First, the window scales with the TTL, so it can be much
// longer than 500ms; with a uniform wait, that alone cut the calls in proportion. Second, the
// wait isn't uniform: it's the window times the square root of a uniform random number, which
// makes short waits rare. The first wait to run out is still short when hundreds of isolates are
// waiting, but few others run out within the next 400ms, before its claim shows up. Simulated
// against the load tests, that cuts the calls a further four to seven times, and they grow far
// more slowly than the number of isolates does.
//
// Under load, this costs little in freshness: with hundreds of isolates waiting, the shortest
// wait is a few hundred milliseconds at most, and that's the one that starts the refresh. With
// light traffic, a single isolate's wait averages two thirds of the window. Clients that got a
// stale response check back up to three times, over roughly 5–10 seconds (see `useRemoteData.ts`
// in the client), which covers the longest wait. And scaling the window with the TTL keeps that
// wait small next to how stale the data was allowed to get anyway.
//
// The longest wait, plus `refresh_timeout`, has to fit within both `cache::REFRESH_AHEAD_GRACE`
// (or the entry expires first) and the 30 seconds `Context::wait_until` allows after a response.
const REFRESH_AHEAD_DELAY_TTL_FRACTION: f64 = 1.0 / 6.0;
const REFRESH_AHEAD_MIN_MAX_DELAY: Duration = Duration::from_millis(500);
const REFRESH_AHEAD_MAX_MAX_DELAY: Duration = Duration::from_secs(5);

// The longest a refresh-ahead waits, for an entry with the given TTL. Entries written by older
// deploys don't record their TTL, and get the shortest window.
fn refresh_ahead_max_delay(ttl: Option<Duration>) -> Duration {
    ttl.map_or(REFRESH_AHEAD_MIN_MAX_DELAY, |ttl| {
        ttl.mul_f64(REFRESH_AHEAD_DELAY_TTL_FRACTION)
            .clamp(REFRESH_AHEAD_MIN_MAX_DELAY, REFRESH_AHEAD_MAX_MAX_DELAY)
    })
}

fn refresh_ahead_delay(ttl: Option<Duration>) -> Duration {
    refresh_ahead_max_delay(ttl).mul_f64(rand::thread_rng().gen_range(0.0..1.0_f64).sqrt())
}

// Called on an edge cache hit that's due for a refresh (see `cache::put_data_cdn_cache`). This
// starts a background refresh to replace it, subject to the same in-flight guard and backoff as a
// refresh from the persistent cache, and returns the freshness to mark the hit with, classified
// the same way too.
//
// Before going to the coordinator, the refresh waits a random moment, sized from the entry's TTL
// (`ttl`, see `REFRESH_AHEAD_DELAY_TTL_FRACTION`), then claims the entry, so that other isolates in
// this datacenter leave it be, and gives up if another isolate got there first. See
// `cache::claim_data_cdn_cache_refresh`. The in-flight guard holds while it waits, so other hits
// on this isolate don't start refreshes of their own.
//
// `refresh` is handed the `Store` for the environment, which we only build once we know a refresh
// is going ahead. Building it costs several KV reads, and most hits on a due entry arrive while a
// refresh is already running. It's also handed `known_hash`, the hash of the coordinator snapshot
// the hit was built from (see `cache::DataCacheHit::source_hash`), so that if the data hasn't
// changed, it can re-stamp the entry rather than fetch the data again.
pub fn refresh_ahead<T, F, R>(
    state: &Arc<AppState>,
    env_id: EnvId,
    uri: Uri,
    known_hash: Option<String>,
    ttl: Option<Duration>,
    refresh: F,
) -> Freshness
where
    T: 'static,
    F: FnOnce(&Store, Uri, Option<String>) -> R + 'static,
    R: Future<Output = Option<(T, CacheWrite)>> + 'static,
{
    let key = RefreshStateKey::new(uri.clone());
    let (action, freshness) = try_begin_refresh(key.clone());

    // This is the hot path, so unlike the persistent-cache path, we don't log when we skip.
    if action != RefreshAction::Spawn {
        return freshness;
    }

    let state_for_refresh = Arc::clone(state);

    let env_id_for_refresh = env_id.clone();

    let refresh = async move {
        let setup = async {
            // We need the environment name for the claim, which is one KV read. The rest of
            // building the store can wait until we know we're going ahead.
            let env_name = Store::env_name_from_id(&state_for_refresh, &env_id_for_refresh).await?;

            if !claim_data_cdn_cache_refresh(&Cache::default(), &env_name, uri.clone()).await {
                return Ok(None);
            }

            Store::from_env_name(&state_for_refresh, env_name)
                .await
                .map(Some)
        };

        match setup.await {
            Ok(Some(store)) => refresh(&store, uri, known_hash).await.into(),
            Ok(None) => RefreshOutcome::Skipped,
            Err(e) => {
                log::warn(log::Message {
                    id: log::Id::RefreshFailedSetup,
                    env: (&env_id_for_refresh).into(),
                    msg: &format!("Failed setting up refresh for `{}`: {}", uri, e),
                });

                RefreshOutcome::Failed
            }
        }
    };

    spawn_refresh(
        &state.ctx,
        refresh,
        key,
        env_id.into(),
        refresh_ahead_delay(ttl),
    );

    freshness
}

pub struct Store {
    noco_client: NocoClient,
    neon_client: NeonClient,
    kv: KvStore,
    coordinator: ObjectNamespace,
    ctx: Arc<Context>,
    env_name: EnvName,
    base_id: BaseId,
    env_config: Config,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Migrator")
            .field("noco_client", &self.noco_client)
            .field("neon_client", &self.neon_client)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct MigrationChange {
    pub old_version: noco::Version,
    pub new_version: noco::Version,
}

// This macro generates methods on the `Store` for fetching data from NocoDB with caching.
//
// We're using the Cloudflare cache API with a short TTL (configurable per-environment, but likely
// on the order of seconds) to reduce the load on the upstream NocoDB instance. We'll call this the
// "edge cache". Using this edge cache means incoming requests will only be routed upstream at most
// once every *n* milliseconds per data center per cache key. This is important, because the NocoDB
// instance is slower and much more expensive to scale than this worker.
//
// Edge cache entries are refreshed *ahead* of expiry. An entry is kept for a grace period past its
// TTL, and a hit after the TTL is still served, but also kicks off a background refresh (see
// `cache::put_data_cdn_cache` and `refresh_ahead`). So as long as requests keep coming in, the edge
// cache never actually expires, and requests never have to wait on NocoDB or go anywhere else.
// Those hits are marked `Stale` (see below), so the client still checks back for the refreshed
// data; that retry is just another cheap edge cache hit.
//
// When traffic is quiet for long enough that an entry does expire, or after it's purged, we need
// to fetch fresh data from NocoDB. However, this runs the risk of a cache stampede, where many
// requests arriving all at once hammer the upstream NocoDB instance. To remedy this, we have a
// second cache stored in KV that never expires. We'll call this the "persistent cache". Requests
// that miss the edge cache will hit the persistent cache instead, which will then kick off a
// background task (that does not block the request from returning) to update both caches with
// fresh data from NocoDB. Like a refresh-ahead, it waits a random moment and claims the refresh
// first, so that one isolate refreshes the entry for the whole datacenter (see
// `cache::claim_data_cdn_cache_refresh`).
//
// Both kinds of background refresh share a locking mechanism to ensure that only one request at a
// time can trigger them, otherwise we would have the same cache stampede problem. See
// `REFRESH_STATE`. That only covers one isolate, though, so refreshes don't go to NocoDB directly.
// They go through the refresh coordinator, which fetches from NocoDB at most once per TTL for
// everyone, and keeps the persistent cache up to date itself. See `coordinator`.
//
// Every response carries a `Freshness` telling the client how current the data is. When we serve
// out of the persistent cache and NocoDB is healthy, we mark it `Stale`, and the client checks
// back on its own schedule to pick up the fresher data. Once a refresh has failed, we mark it
// `Backoff` instead and the client does not retry at all — retrying would only add to the load
// that's keeping NocoDB down.
//
// Note that `Backoff` is keyed off whether upstream has been failing, *not* off whether we happen
// to have a refresh in flight at this instant. During an outage a doomed probe is in flight much
// of the time, and treating that as "fresher data is on its way" would tell the client to come
// back for something that isn't coming.
macro_rules! get_data {
    {
        fn_name: $fn_name:ident,
        refresh_fn_name: $refresh_fn_name:ident,
        type_name: $type_name:ty,
        endpoint: $endpoint:expr,
        get_api_fn: $get_api_fn:path,
        get_cached_fn: $get_cached_fn:path,
        put_cached_fn: $put_cached_fn:path,
        cache_key: $cache_key:expr,
    } => {
        // Get the latest data, by way of the refresh coordinator. On success, this resolves to the
        // response body, along with a future that writes the data to the edge cache; the caller
        // decides whether to await that or hand it to `Context::wait_until`.
        //
        // If `known_hash` is set (see `refresh_ahead`) and the coordinator's data still has that
        // hash, there's no body. The future re-stamps the existing edge cache entry instead. With
        // `known_hash` unset, a successful refresh always has a body.
        //
        // The returned future owns everything it needs, so it can outlive the request.
        pub fn $refresh_fn_name<T, F>(
            &self,
            uri: Uri,
            to_body: F,
            known_hash: Option<String>,
        ) -> impl Future<Output = Option<(Option<T>, CacheWrite)>> + use<T, F>
        where
            T: Serialize + Clone + 'static,
            F: FnOnce($type_name) -> T + 'static,
        {
            let kv = self.kv.clone();
            let env_name = self.env_name.clone();
            let noco_client = self.noco_client.clone();
            let base_id = self.base_id.clone();
            let coordinator = self.coordinator.clone();
            let cache_ttl = self.cache_ttl();

            async move {
                // The coordinator keeps the persistent cache up to date itself. The kill switch
                // falls back to fetching from NocoDB directly, the way every isolate used to, and
                // then it's on us to write the persistent cache too.
                let (value, fetched_at_ms, value_for_kv, source_hash): (
                    $type_name,
                    i64,
                    Option<$type_name>,
                    Option<String>,
                ) =
                    if config::use_refresh_coordinator() {
                        let result = coordinator::fetch::<$type_name>(
                            &coordinator,
                            &env_name,
                            &base_id,
                            $endpoint,
                            cache_ttl,
                            false,
                            known_hash.as_deref(),
                        )
                        .await;

                        match result {
                            Ok(Fetched::Value { value, fetched_at_ms, hash }) => {
                                (value, fetched_at_ms, None, hash)
                            }
                            Ok(Fetched::NotModified { fetched_at_ms }) => {
                                // The coordinator only answers this way when we sent a hash.
                                let Some(source_hash) = known_hash else {
                                    log::warn(log::Message {
                                        id: log::Id::RefreshFailedUnexpectedNotModified,
                                        env: (&env_name).into(),
                                        msg: &format!(
                                            "The refresh coordinator said `{}` was unchanged, but we didn't send a hash.",
                                            $cache_key,
                                        ),
                                    });

                                    return None;
                                };

                                let restamp = async move {
                                    restamp_data_cdn_cache(
                                        &Cache::default(),
                                        env_name,
                                        cache_ttl,
                                        fetched_at_ms,
                                        &source_hash,
                                        uri,
                                    )
                                    .await;
                                };

                                return Some((None, restamp.boxed_local()));
                            }
                            Err(e) => {
                                let id = match e {
                                    coordinator::FetchError::Unreachable(_) => {
                                        log::Id::RefreshFailedCoordinatorUnreachable
                                    }
                                    coordinator::FetchError::Failed(_) => {
                                        log::Id::RefreshFailedCoordinatorError
                                    }
                                };

                                log::warn(log::Message {
                                    id,
                                    env: (&env_name).into(),
                                    msg: &format!(
                                        "Failed getting `{}` from the refresh coordinator: {}",
                                        $cache_key,
                                        e,
                                    ),
                                });

                                return None;
                            }
                        }
                    } else {
                        let fetched_at_ms = now_ms();

                        let table_ids = match Self::get_table_ids(&kv, &env_name, &noco_client, &base_id).await {
                            Ok(table_ids) => table_ids,
                            Err(e) => {
                                log::warn(log::Message {
                                    id: log::Id::RefreshFailedGetTableIds,
                                    env: (&env_name).into(),
                                    msg: &format!(
                                        "Failed getting table IDs from NocoDB: {}",
                                        e,
                                    ),
                                });

                                return None;
                            }
                        };

                        match $get_api_fn(&noco_client, &table_ids).await {
                            Ok(value) => {
                                let value_for_kv = value.clone();
                                (value, fetched_at_ms, Some(value_for_kv), None)
                            }
                            Err(e) => {
                                log::warn(log::Message {
                                    id: log::Id::RefreshFailedGetApi,
                                    env: (&env_name).into(),
                                    msg: &format!(
                                        "Failed getting `{}` from NocoDB: {}",
                                        $cache_key,
                                        e,
                                    ),
                                });

                                return None;
                            }
                        }
                    };

                let body = to_body(value);
                let body_for_cache = body.clone();

                let write_cache = async move {
                    log::log(log::Message {
                        id: log::Id::RefreshSucceededEdgeCacheWrite,
                        env: (&env_name).into(),
                        msg: &format!(
                            "Writing latest `{}` to the edge cache.",
                            $cache_key,
                        ),
                    });

                    if let Some(value) = value_for_kv
                        && let Err(e) = $put_cached_fn(&kv, &env_name, &value).await
                    {
                        log::warn(log::Message {
                            id: log::Id::RefreshSucceededPersistentCacheWriteFailed,
                            env: (&env_name).into(),
                            msg: &format!(
                                "Failed putting `{}` in the persistent cache: {}",
                                $cache_key,
                                e,
                            ),
                        });
                    }

                    // Responses that hit the edge cache are by definition fresh; this entry is
                    // only written after a successful refresh. Marking it otherwise would catch
                    // the client in an infinite retry loop.
                    //
                    // Hits past the TTL are the exception, and get re-marked on the way out. See
                    // `cache::with_freshness`.
                    let response_for_edge_cache_result = worker::Response::try_from(
                        EtagJson(DataResponseEnvelope::new(Freshness::Fresh, body_for_cache))
                        .into_response()
                    );

                    let response_for_edge_cache = match response_for_edge_cache_result {
                        Ok(response) => response,
                        Err(_) => return,
                    };

                    put_data_cdn_cache(
                        &Cache::default(),
                        env_name,
                        cache_ttl,
                        fetched_at_ms,
                        source_hash.as_deref(),
                        uri,
                        response_for_edge_cache,
                    ).await;
                };

                Some((Some(body), write_cache.boxed_local()))
            }
        }

        // Serve data on an edge cache miss: out of the persistent cache if it has anything,
        // otherwise straight from NocoDB.
        #[worker::send]
        pub async fn $fn_name<T, F>(&self, uri: Uri, to_body: F) -> Result<http::Response<Body>, Error>
        where
            T: Serialize + Clone + 'static,
            F: FnOnce($type_name) -> T + Clone + 'static,
        {

            let cached_value = match $get_cached_fn(&self.kv, &self.env_name).await {
                Ok(Some(value)) => {
                    log::log(log::Message {
                        id: log::Id::PersistentCacheHit,
                        env: (&self.env_name).into(),
                        msg: &format!("Returning stale `{}` from the persistent cache.", $cache_key),
                    });

                    Some(value)
                }
                Ok(None) => {
                    None
                }
                Err(_) => {
                    log::warn(log::Message {
                        id: log::Id::PersistentCacheReadFailed,
                        env: (&self.env_name).into(),
                        msg: &format!("Failed getting `{}` from the persistent cache.", $cache_key),
                    });

                    None
                }
            };

            let refresh_key = RefreshStateKey::new(uri.clone());

            match cached_value {
                Some(cached_value) => {
                    let (action, freshness) = try_begin_refresh(refresh_key.clone());

                    match action {
                        RefreshAction::Spawn => {
                            // Wait and claim the refresh first, the same as a refresh-ahead does,
                            // since every isolate in the datacenter is missing the entry too. See
                            // `cache::claim_data_cdn_cache_refresh`.
                            let env_name = self.env_name.clone();
                            let claim_uri = uri.clone();

                            // There's no edge cache entry to re-stamp here, so we need the data.
                            let refresh = self.$refresh_fn_name(uri, to_body.clone(), None);

                            let refresh = async move {
                                let claimed = claim_data_cdn_cache_refresh(
                                    &Cache::default(),
                                    &env_name,
                                    claim_uri,
                                )
                                .await;

                                if !claimed {
                                    return RefreshOutcome::Skipped;
                                }

                                RefreshOutcome::from(refresh.await)
                            };

                            spawn_refresh(
                                &self.ctx,
                                refresh,
                                refresh_key,
                                self.env_name.clone().into(),
                                refresh_ahead_delay(Some(self.cache_ttl())),
                            );
                        }
                        RefreshAction::AlreadyInFlight => {
                            log::log(log::Message {
                                id: log::Id::RefreshAlreadyInFlight,
                                env: (&self.env_name).into(),
                                msg: &format!(
                                    "Skipping background refresh for `{}` (already in flight).",
                                    $cache_key,
                                ),
                            });
                        }
                        RefreshAction::InBackoff { remaining_ms } => {
                            log::log(log::Message {
                                id: log::Id::RefreshInBackoff,
                                env: (&self.env_name).into(),
                                msg: &format!(
                                    "Skipping background refresh for `{}` ({}ms of backoff remaining).",
                                    $cache_key,
                                    remaining_ms,
                                ),
                            });
                        }
                    }

                    let body = to_body(cached_value);

                    Ok(EtagJson(DataResponseEnvelope::new(freshness, body)).into_response())
                },
                None => {
                    // The persistent cache is empty, which should only be the case for new
                    // environments or after the cache is manually cleared. We need to block and
                    // wait for the upstream request, because we have nothing else to serve.

                    // If upstream is in cooldown, we would only be making the caller wait on a
                    // request we expect to fail. Fail fast instead of piling onto the load that's
                    // keeping NocoDB down; the response is a 503 either way.
                    if let Some(remaining_ms) = backoff_remaining_ms(&refresh_key) {
                        log::warn(log::Message {
                            id: log::Id::RequestFailedRefreshBlockedByBackoff,
                            env: (&self.env_name).into(),
                            msg: &format!(
                                "Not fetching `{}` from NocoDB: the persistent cache is empty and upstream is in backoff for another {}ms.",
                                $cache_key,
                                remaining_ms,
                            ),
                        });

                        return Err(Error::NocoUnavailable);
                    }

                    // Deliberately no in-flight guard and no timeout of our own on this path. A
                    // legitimate cold start — a new environment, or one whose cache was just
                    // cleared — has to be allowed to block and fetch. Every request here waits on
                    // the coordinator, which makes them all share one fetch from NocoDB.
                    // Without a `known_hash`, a successful refresh always has a body.
                    let latest = self
                        .$refresh_fn_name(uri, to_body, None)
                        .await
                        .and_then(|(body, write_cache)| Some((body?, write_cache)));

                    finish_refresh(latest.is_some(), &refresh_key, (&self.env_name).into());

                    if let Some((body, write_cache)) = latest {
                        self.ctx.wait_until(write_cache);

                        // This data came straight from NocoDB, so it's as current as it gets. The
                        // edge cache is populated in the background above, so there's nothing for
                        // the client to check back for.
                        Ok(EtagJson(DataResponseEnvelope::new(Freshness::Fresh, body))
                            .into_response())
                    } else {
                        Err(Error::NocoUnavailable)
                    }
                },
            }
        }
    }
}

impl Store {
    pub async fn from_env_name(state: &AppState, env_name: EnvName) -> Result<Self, Error> {
        let kv = state.kv.clone();
        let ctx = Arc::clone(&state.ctx);

        let api_token = kv::get_api_token(&kv, &env_name)
            .await
            .map_err(Error::Internal)?
            .ok_or(Error::NoApiToken)?;

        let env_config = kv::get_env_config(&kv, &env_name)
            .await
            .map_err(Error::Internal)?;

        // The Postgres database is the source of truth for the base ID, but we cache it in KV to
        // avoid needing to open a separate Postgres connection per request. Otherwise, heavy load
        // would exhaust the connection pool and cause this worker to start returning 500 errors.
        let base_id = match kv::get_base_id(&kv, &env_name)
            .await
            .map_err(Error::Internal)?
        {
            Some(base_id) => base_id,
            None => {
                let db_client = DbClient::connect(
                    &Option::<DbConnectionConfig>::from(env_config.clone())
                        .ok_or(Error::MissingEnvConfig)?,
                )
                .await
                .map_err(Error::Internal)?;

                let base_id = db_client
                    .get_base()
                    .await
                    .map_err(Error::Internal)?
                    .ok_or(Error::NoBaseId)?;

                if let Err(e) = kv::put_base_id(&kv, &env_name, &base_id).await {
                    // This need not be a fatal error.
                    log::warn(log::Message {
                        id: log::Id::PersistentCacheWriteBaseIdFailed,
                        env: (&env_name).into(),
                        msg: &format!("Failed to put base ID in the persistent cache: {}", e,),
                    });
                }

                base_id
            }
        };

        let dash_origin = url::dash_origin(&env_name).map_err(Error::Internal)?;

        let noco_client = NocoClient::new(dash_origin.clone(), api_token);
        let neon_client = NeonClient::new();

        Ok(Self {
            noco_client,
            neon_client,
            kv,
            coordinator: state.coordinator.clone(),
            ctx,
            env_name,
            base_id,
            env_config,
        })
    }

    async fn connect_db(&self) -> Result<DbClient, Error> {
        DbClient::connect(
            &Option::<DbConnectionConfig>::from(self.env_config.clone())
                .ok_or(Error::MissingEnvConfig)?,
        )
        .await
        .map_err(Error::Internal)
    }

    pub async fn from_env_id(state: &AppState, env_id: &EnvId) -> Result<Self, Error> {
        let env_name = Self::env_name_from_id(state, env_id).await?;

        Self::from_env_name(state, env_name).await
    }

    async fn env_name_from_id(state: &AppState, env_id: &EnvId) -> Result<EnvName, Error> {
        kv::get_id_env(&state.kv, env_id)
            .await
            .map_err(Error::Internal)?
            .ok_or(Error::NoEnvId)
    }

    pub fn env_name(&self) -> &EnvName {
        &self.env_name
    }

    fn cache_ttl(&self) -> Duration {
        crate::cache::cache_ttl(&self.env_config)
    }

    pub(crate) async fn get_table_ids(
        kv: &KvStore,
        env_name: &EnvName,
        noco_client: &NocoClient,
        base_id: &BaseId,
    ) -> Result<TableIds, Error> {
        Ok(
            match kv::get_tables(kv, env_name)
                .await
                .and_then(TableIds::try_from)
            {
                Ok(table_ids) => table_ids,
                Err(e) => {
                    log::log(log::Message {
                        id: log::Id::PersistentCacheReadTableIdsFailed,
                        env: (env_name).into(),
                        msg: &format!("Failed to get table IDs from the persistent cache: {}", e,),
                    });

                    let table_ids = noco::list_tables(noco_client, base_id)
                        .await
                        .map_err(Error::Internal)?;

                    kv::put_tables(kv, env_name, &table_ids)
                        .await
                        .map_err(Error::Internal)?;

                    table_ids.try_into().map_err(Error::Internal)?
                }
            },
        )
    }

    get_data! {
        fn_name: get_events,
        refresh_fn_name: refresh_events,
        type_name: Vec<noco::Event>,
        endpoint: Endpoint::Events,
        get_api_fn: noco::get_events,
        get_cached_fn: kv::get_cached_events,
        put_cached_fn: kv::put_cached_events,
        cache_key: "events",
    }

    get_data! {
        fn_name: get_people,
        refresh_fn_name: refresh_people,
        type_name: Vec<noco::Person>,
        endpoint: Endpoint::People,
        get_api_fn: noco::get_people,
        get_cached_fn: kv::get_cached_people,
        put_cached_fn: kv::put_cached_people,
        cache_key: "people",
    }

    get_data! {
        fn_name: get_locations,
        refresh_fn_name: refresh_locations,
        type_name: Vec<noco::Location>,
        endpoint: Endpoint::Locations,
        get_api_fn: noco::get_locations,
        get_cached_fn: kv::get_cached_locations,
        put_cached_fn: kv::put_cached_locations,
        cache_key: "locations",
    }

    get_data! {
        fn_name: get_info,
        refresh_fn_name: refresh_info,
        type_name: noco::Info,
        endpoint: Endpoint::Info,
        get_api_fn: noco::get_info,
        get_cached_fn: kv::get_cached_info,
        put_cached_fn: kv::put_cached_info,
        cache_key: "info",
    }

    get_data! {
        fn_name: get_pages,
        refresh_fn_name: refresh_pages,
        type_name: Vec<noco::Page>,
        endpoint: Endpoint::Pages,
        get_api_fn: noco::get_pages,
        get_cached_fn: kv::get_cached_pages,
        put_cached_fn: kv::put_cached_pages,
        cache_key: "pages",
    }

    get_data! {
        fn_name: get_announcements,
        refresh_fn_name: refresh_announcements,
        type_name: Vec<noco::Announcement>,
        endpoint: Endpoint::Announcements,
        get_api_fn: noco::get_announcements,
        get_cached_fn: kv::get_cached_announcements,
        put_cached_fn: kv::put_cached_announcements,
        cache_key: "announcements",
    }

    get_data! {
        fn_name: get_files,
        refresh_fn_name: refresh_files,
        type_name: Vec<noco::File>,
        endpoint: Endpoint::Files,
        get_api_fn: noco::get_files,
        get_cached_fn: kv::get_cached_files,
        put_cached_fn: kv::put_cached_files,
        cache_key: "files",
    }

    get_data! {
        fn_name: get_vendors,
        refresh_fn_name: refresh_vendors,
        type_name: Vec<noco::Vendor>,
        endpoint: Endpoint::Vendors,
        get_api_fn: noco::get_vendors,
        get_cached_fn: kv::get_cached_vendors,
        put_cached_fn: kv::put_cached_vendors,
        cache_key: "vendors",
    }

    get_data! {
        fn_name: get_vendor_pages,
        refresh_fn_name: refresh_vendor_pages,
        type_name: Vec<noco::VendorPage>,
        endpoint: Endpoint::VendorPages,
        get_api_fn: noco::get_vendor_pages,
        get_cached_fn: kv::get_cached_vendor_pages,
        put_cached_fn: kv::put_cached_vendor_pages,
        cache_key: "vendor-pages",
    }

    get_data! {
        fn_name: get_passwords,
        refresh_fn_name: refresh_passwords,
        type_name: Vec<noco::Password>,
        endpoint: Endpoint::Passwords,
        get_api_fn: noco::get_passwords,
        get_cached_fn: kv::get_cached_passwords,
        put_cached_fn: kv::put_cached_passwords,
        cache_key: "passwords",
    }

    // Refresh the cache specifically with the latest announcements from NocoDB. This is necessary
    // because we send out push notifications for announcements.
    #[worker::send]
    pub async fn refresh_announcements_cache(&self, env_id: &EnvId) -> Result<(), Error> {
        if config::use_refresh_coordinator() {
            // Force a fetch, since the coordinator's latest data may well predate the new
            // announcement. The coordinator writes the persistent cache before it answers, and we
            // don't need the data itself.
            coordinator::fetch::<IgnoredAny>(
                &self.coordinator,
                &self.env_name,
                &self.base_id,
                Endpoint::Announcements,
                self.cache_ttl(),
                true,
                None,
            )
            .await
            .map_err(|e| Error::Internal(e.into()))?;
        } else {
            let table_ids =
                Self::get_table_ids(&self.kv, &self.env_name, &self.noco_client, &self.base_id)
                    .await?;

            let announcements = noco::get_announcements(&self.noco_client, &table_ids)
                .await
                .map_err(Error::Internal)?;

            // Refresh the persistent cache.
            kv::put_cached_announcements(&self.kv, &self.env_name, &announcements)
                .await
                .map_err(Error::Internal)?;
        }

        // Purge the edge cache for the announcements endpoint so incoming requests hit the
        // persistent cache. We only purge this endpoint--not the whole environment.
        let announcements_url = url::announcements_api_url(env_id).map_err(Error::Internal)?;

        cf::Client::new()
            .purge_cache_urls(&config::cloudflare_zone_id(), &[announcements_url])
            .await
            .map_err(Error::Internal)?;

        Ok(())
    }

    #[worker::send]
    pub async fn create_backup(&self, kind: PostBackupKind) -> Result<(), Error> {
        let backup_branch = match kind {
            PostBackupKind::Deployment => BackupSnapshot::Deployment,
        };

        let project_id = self
            .neon_client
            .lookup_project(&self.env_name.clone().into())
            .await
            .map_err(Error::Internal)?;

        self.neon_client
            .create_backup(&project_id, backup_branch)
            .await
            .map_err(Error::Internal)?;

        Ok(())
    }

    pub async fn migrate(&self) -> Result<MigrationChange, Error> {
        let db_client = self.connect_db().await?;

        let old_version = db_client
            .get_current_migration()
            .await
            .map_err(Error::Internal)?;

        let migration_state = MigrationState::existing(old_version, self.base_id.clone());

        let migrator = noco::Migrator::new(&self.noco_client, &self.neon_client, &db_client);

        let ExistingMigrationState {
            version: new_version,
            ..
        } = migrator
            .migrate(&self.env_name, migration_state)
            .await
            .map_err(Error::Internal)?;

        // A migration may add or remove tables, so the cached table IDs may be out of date. Some
        // tables are optional in `TableIds`, so a stale cache wouldn't necessarily fail to parse
        // and trigger a refetch on its own.
        if new_version != old_version
            && let Err(e) = kv::delete_tables(&self.kv, &self.env_name).await
        {
            log::warn(log::Message {
                id: log::Id::PersistentCacheClearTableIdsFailed,
                env: (&self.env_name).into(),
                msg: &format!(
                    "Failed to clear table IDs from the persistent cache after migration from {} to {}: {}",
                    old_version, new_version, e,
                ),
            });
        }

        // A migration may add date/time columns, so make sure they're in the configured timezone.
        self.sync_column_timezones(self.env_config.timezone.as_deref())
            .await
            .map_err(|err| {
                Error::Internal(anyhow::anyhow!(
                    "Migrations were applied, but updating the timezone of the date/time columns in NocoDB failed. Apply migrations again to retry: {err:#}"
                ))
            })?;

        Ok(MigrationChange {
            old_version,
            new_version,
        })
    }

    // Set the timezone of the date/time columns in NocoDB. We take the timezone as a parameter
    // rather than reading it from the stored config, because KV reads may be stale immediately
    // after the config is updated.
    pub async fn sync_column_timezones(&self, timezone: Option<&str>) -> anyhow::Result<()> {
        noco::sync_column_timezones(
            &self.noco_client,
            &self.base_id,
            timezone,
            (&self.env_name).into(),
        )
        .await
    }

    #[worker::send]
    pub async fn delete_base(&self) -> Result<(), Error> {
        let project_id = self
            .neon_client
            .lookup_project(&self.env_name.clone().into())
            .await
            .map_err(Error::Internal)?;

        // Back up the database in case we delete the NocoDB base accidentally.
        self.neon_client
            .create_backup(&project_id, BackupSnapshot::BaseDeletion)
            .await
            .map_err(Error::Internal)?;

        // Do this first, in case the deletion fails and we need to roll back. Deleting the cache
        // is non-destructive, but *not* deleting the cache after we've deleted the base would
        // leave the environment in an inconsistent state.
        kv::delete_cache(&self.kv, &self.env_name)
            .await
            .map_err(Error::Internal)?;

        let db_client = self.connect_db().await?;

        self.neon_client
            .with_rollback(&self.env_name, async || {
                let result = {
                    noco::delete_base(&self.noco_client, &self.base_id, (&self.env_name).into())
                        .await?;
                    db_client.delete_base(&self.base_id).await?;
                    Ok(())
                };

                match result {
                    Err(e) => {
                        log::error(log::Message {
                            id: log::Id::RequestFailedDeleteBase,
                            env: (&self.env_name).into(),
                            msg: &format!(
                                "Failed deleting base `{}`, rolling back: {:?}",
                                self.base_id, e
                            ),
                        });
                        Err(e)
                    }
                    Ok(_) => Ok(()),
                }
            })
            .await
            .map_err(Error::Internal)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_ahead_window_is_a_fraction_of_the_ttl() {
        assert_eq!(
            refresh_ahead_max_delay(Some(Duration::from_secs(12))),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn refresh_ahead_window_has_a_floor() {
        assert_eq!(
            refresh_ahead_max_delay(Some(Duration::from_secs(1))),
            REFRESH_AHEAD_MIN_MAX_DELAY
        );
    }

    #[test]
    fn refresh_ahead_window_has_a_ceiling() {
        assert_eq!(
            refresh_ahead_max_delay(Some(Duration::from_secs(600))),
            REFRESH_AHEAD_MAX_MAX_DELAY
        );
    }

    #[test]
    fn refresh_ahead_window_defaults_to_the_floor() {
        assert_eq!(refresh_ahead_max_delay(None), REFRESH_AHEAD_MIN_MAX_DELAY);
    }

    #[test]
    fn refresh_ahead_delay_stays_within_the_window() {
        let ttl = Some(Duration::from_secs(30));

        for _ in 0..1_000 {
            assert!(refresh_ahead_delay(ttl) <= refresh_ahead_max_delay(ttl));
        }
    }
}

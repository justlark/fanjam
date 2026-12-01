use std::time::Duration;

use axum::{
    body::Body,
    extract::Request,
    http::{self, HeaderValue, StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use worker::Cache;

use crate::{
    api::{DataResponseEnvelope, Freshness},
    config,
    env::{Config, EnvName},
    error::Error,
    log,
};

// How long an edge cache entry for a data endpoint is kept past its TTL. Within this window, a hit
// is still served (marked stale), but also kicks off a background refresh. See
// `put_data_cdn_cache`.
//
// This needs to comfortably cover a refresh, including a slow one against a NocoDB instance waking
// from suspend. Past it, requests fall through to the persistent cache.
const REFRESH_AHEAD_GRACE: Duration = Duration::from_secs(30);

// Set on edge cache entries for data endpoints, holding the time (as epoch milliseconds) at which
// the entry falls due for a refresh. Internal; stripped before the response is served.
const REFRESH_AT_HEADER: &str = "X-Sparklefish-Refresh-At";

// Set on edge cache entries for data endpoints, holding the hash of the refresh coordinator
// snapshot the entry was built from, and the ID of the Worker version that built it. Together,
// they let a refresh ask the coordinator for just a fetch time when the data hasn't changed, and
// re-stamp the entry it already has. See `restamp_data_cdn_cache`. Internal; stripped before the
// response is served.
const SOURCE_HASH_HEADER: &str = "X-Sparklefish-Source-Hash";
const VERSION_HEADER: &str = "X-Sparklefish-Version";

// Set on edge cache entries for data endpoints, holding the environment's cache TTL in milliseconds,
// so that a hit can size the wait before a refresh-ahead (see `store::refresh_ahead`) without
// reading the environment's config from KV. Internal; stripped before the response is served.
const TTL_HEADER: &str = "X-Sparklefish-Ttl";

// Set on the claim marker for a data endpoint's edge cache entry (see
// `claim_data_cdn_cache_refresh`): the refresh time of the entry it claims, and the time (as epoch
// milliseconds) until which no other isolate should start a refresh of it.
const CLAIM_REFRESH_AT_HEADER: &str = "X-Sparklefish-Claim-Refresh-At";
const CLAIMED_UNTIL_HEADER: &str = "X-Sparklefish-Claimed-Until";

// Appended to a data endpoint's cache key to get the key of its claim marker. Cache keys never
// carry a query (see `cache_key_uri`), so no response can land here by accident.
const CLAIM_KEY_QUERY: &str = "refresh-claim";

// How long a claim on a refresh lasts. A refresh normally finishes well within this. If it takes
// longer, or fails, the next isolate to get a hit after the claim runs out starts another, so this
// also bounds how long a failed refresh can hold up the next attempt.
//
// This needs to be well short of `REFRESH_AHEAD_GRACE`, so that a few attempts fit in before the
// entry expires.
const REFRESH_CLAIM_DURATION: Duration = Duration::from_secs(5);

// How long responses for an environment stay in the edge cache. Configurable per-environment,
// falling back to a global default.
//
// Note that `s-maxage` has second granularity, so a sub-second value here rounds down to zero and
// disables edge caching entirely for the environment.
pub fn cache_ttl(env_config: &Config) -> Duration {
    env_config
        .cache_ttl
        .map(Duration::from_millis)
        .unwrap_or_else(config::noco_default_cdn_cache_ttl)
}

// Convert a URL to a cache key. We drop query params; our API endpoints don't use them.
pub fn cache_key_uri(uri: &Uri) -> anyhow::Result<Uri> {
    let mut parts = uri.clone().into_parts();
    let path = parts
        .path_and_query
        .as_ref()
        .map_or("/", |path_and_query| path_and_query.path());
    parts.path_and_query = Some(path.parse()?);
    Ok(Uri::from_parts(parts)?)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EtagJson<T>(pub T);

impl<T> IntoResponse for EtagJson<DataResponseEnvelope<T>>
where
    T: Serialize,
{
    fn into_response(self) -> Response {
        let mut buf = Vec::new();

        // We canonicalize before computing an etag so that semantically equivalent JSON produces
        // the same etag, preventing cache misses due to differences in key ordering.
        //
        // The hash deliberately covers the whole envelope, `freshness` included. The browser makes
        // conditional requests on its own and answers a 304 with the body it stored, `freshness`
        // and all. If the same data got the same etag whether stale or fresh, a stale response
        // could resolve to a stored fresh body (so the client never checks back for the update
        // that's on its way), or a fresh one to a stored stale body (so it retries for nothing).
        let etag = {
            let mut hash_buf = Vec::new();
            serde_json_canonicalizer::to_writer(&self.0, &mut hash_buf).ok();
            let hash = blake3::hash(&hash_buf);
            HeaderValue::from_str(&format!("W/\"{}\"", hash.to_hex()))
                .expect("Invalid ETag header value")
        };

        let serialize_result = serde_json::to_writer(&mut buf, &self.0);

        match serialize_result {
            Ok(()) => {
                let mut response = (
                    [
                        (
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        ),
                        (
                            header::CACHE_CONTROL,
                            HeaderValue::from_static("public, no-cache"),
                        ),
                    ],
                    buf,
                )
                    .into_response();

                response.headers_mut().insert(header::ETAG, etag);

                response
            }
            Err(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"))],
                err.to_string(),
            )
                .into_response(),
        }
    }
}

pub async fn if_none_match_middleware(request: Request, next: Next) -> impl IntoResponse {
    let request_etag = request
        .headers()
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let response = next.run(request).await;

    let response_etag = response
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok());

    if let (Some(request_etag), Some(response_etag)) = (request_etag, response_etag)
        && weak_etags_match(&request_etag, response_etag)
    {
        return StatusCode::NOT_MODIFIED.into_response();
    }

    response
}

fn weak_etags_match(a: &str, b: &str) -> bool {
    let a = a.strip_prefix("W/").unwrap_or(a);
    let b = b.strip_prefix("W/").unwrap_or(b);
    a == b
}

pub async fn get_cdn_cache(cache: &Cache, uri: Uri) -> Result<Option<http::Response<Body>>, Error> {
    Ok(cache
        .get(uri.to_string(), false)
        .await
        .map_err(|err| Error::Internal(err.into()))?
        .map(http::Response::from)
        .map(|mut response| {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, no-cache"),
            );
            response
        }))
}

pub async fn put_cdn_cache(
    cache: &Cache,
    env_name: EnvName,
    ttl: Duration,
    uri: Uri,
    mut response: worker::Response,
) {
    let env_name_for_tag = env_name.clone();
    let uri_for_log = uri.to_string();

    let result = async move || -> anyhow::Result<()> {
        response.headers_mut().set(
            "Cache-Control",
            &format!("public, s-maxage={}", ttl.as_secs()),
        )?;

        // Tag the cache entry with the environment name so we can invalidate the cache on a
        // per-environment basis if necessary.
        response
            .headers_mut()
            .set("Cache-Tag", &format!("env/{}", env_name_for_tag))?;

        cache.put(uri.to_string(), response).await?;

        Ok(())
    };

    if let Err(err) = result().await {
        log::error(log::Message {
            id: log::Id::EdgeCacheWriteFailed,
            env: (&env_name).into(),
            msg: &format!("Failed putting `{}` in the edge cache.", uri_for_log),
        });

        log::error(log::Message {
            id: log::Id::EdgeCacheWriteFailedPut,
            env: (&env_name).into(),
            msg: &format!("Failed putting response in the edge cache: {}", err),
        });
    }
}

// An edge cache hit for a data endpoint.
pub struct DataCacheHit {
    pub response: http::Response<Body>,

    // Whether the entry has outlived its TTL. If so, the caller should start a background refresh
    // (unless `refresh_claimed`), and must re-mark the response with `with_freshness` before
    // serving it.
    pub refresh_due: bool,

    // Whether an isolate has already claimed the refresh for this entry (see
    // `claim_data_cdn_cache_refresh`), in which case the caller shouldn't start another. The
    // response still needs re-marking if `refresh_due`, since a refresh is on its way. Only looked
    // up when `refresh_due`.
    pub refresh_claimed: bool,

    // The hash of the coordinator snapshot this entry was built from, if the running version of
    // the Worker built it. If the coordinator still has the same data, the refresh can re-stamp
    // this entry instead of fetching the data again.
    //
    // `None` for an entry built by any other version, because the same data might not produce
    // the same response body anymore (say, a deploy added a field or bumped the schema version).
    // Re-stamping it would keep serving the old body for as long as the data didn't change.
    pub source_hash: Option<String>,

    // The environment's cache TTL when this entry was written. `None` for an entry written by an
    // older deploy.
    pub ttl: Option<Duration>,
}

// Just enough of a `DataResponseEnvelope` to re-mark it, without knowing the type of the value.
#[derive(Deserialize)]
struct CachedEnvelope {
    schema_version: u32,
    value: serde_json::Value,
}

// Re-mark an edge cache entry for a data endpoint with a different freshness.
//
// Entries are always stored as fresh, but a hit past the TTL has a refresh on its way, and the
// client needs to know to check back for it. Otherwise, while an organizer is building the
// schedule with a short TTL, their changes wouldn't show up until they reloaded a second time.
//
// This means parsing and re-serializing the body, but only for the hits that land between an entry
// falling due and its replacement being written.
pub async fn with_freshness(
    response: http::Response<Body>,
    freshness: Freshness,
) -> anyhow::Result<Response> {
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let cached: CachedEnvelope = serde_json::from_slice(&body)?;

    // Keep the cached schema version, rather than going through `DataResponseEnvelope::new`. An
    // entry written before a deploy that bumped it still has the old shape.
    Ok(EtagJson(DataResponseEnvelope {
        freshness,
        schema_version: cached.schema_version,
        value: cached.value,
    })
    .into_response())
}

// Look up a data endpoint in the edge cache. Entries for these are written by
// `put_data_cdn_cache`.
pub async fn get_data_cdn_cache(cache: &Cache, uri: Uri) -> Result<Option<DataCacheHit>, Error> {
    let Some(mut response) = get_cdn_cache(cache, uri.clone()).await? else {
        return Ok(None);
    };

    let headers = response.headers_mut();
    let now = now_ms();

    // An entry without the header predates refresh-ahead. Leave it to expire on its own.
    let refresh_at = headers
        .remove(REFRESH_AT_HEADER)
        .and_then(|value| value.to_str().ok()?.parse::<i64>().ok());
    let refresh_due = refresh_at.is_some_and(|refresh_at| now >= refresh_at);

    let source_hash = headers.remove(SOURCE_HASH_HEADER);
    let version = headers.remove(VERSION_HEADER);

    let ttl = headers
        .remove(TTL_HEADER)
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
        .map(Duration::from_millis);

    // Only a due entry can be claimed, so only then is the extra lookup worth it. A claim we can't
    // read counts as no claim; the worst that does is start one more refresh, as before claims.
    let refresh_claimed = match refresh_at {
        Some(refresh_at) if refresh_due => get_claim(cache, &uri)
            .await
            .ok()
            .flatten()
            .is_some_and(|claim| claim.is_live(refresh_at, now)),
        _ => false,
    };

    let source_hash = match (config::version_id(), version, source_hash) {
        (Some(current), Some(version), Some(hash)) if version.as_bytes() == current.as_bytes() => {
            hash.to_str().ok().map(str::to_string)
        }
        _ => None,
    };

    Ok(Some(DataCacheHit {
        response,
        refresh_due,
        refresh_claimed,
        source_hash,
        ttl,
    }))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// Parse a header holding epoch milliseconds.
fn header_ms(value: Option<String>) -> Option<i64> {
    value?.parse().ok()
}

// Copy an edge cache entry we've read back, so that we can change its headers and put it back.
async fn copy_cached(mut cached: worker::Response) -> worker::Result<worker::Response> {
    // `Headers::clone` makes an independent, mutable copy.
    let headers = cached.headers().clone();

    // Drop anything the cache added on the way out. In particular, an `Age` carried over into the
    // new entry could count against its `s-maxage`.
    headers.delete("Age")?;
    headers.delete("CF-Cache-Status")?;

    let body = cached.bytes().await?;

    Ok(worker::Response::from_bytes(body)?.with_headers(headers))
}

// The refresh time a claim records when there's no entry to claim, because it's expired or been
// purged. No real entry falls due at 0, so a claim on a missing entry never covers a real one, and
// a claim on a real entry never covers a missing one.
const MISSING_ENTRY_REFRESH_AT: i64 = 0;

// A claim on the refresh of a data endpoint's edge cache entry, as read back from its marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClaimMarker {
    // The refresh time of the entry that was claimed, or `MISSING_ENTRY_REFRESH_AT` if there was
    // none. A claim only covers that entry: once it's replaced, the new one falls due at a
    // different time, and a leftover claim on the old one shouldn't hold up its refresh.
    refresh_at: i64,

    // When the claim runs out, as epoch milliseconds.
    claimed_until: i64,
}

impl ClaimMarker {
    // Whether this claim still covers an entry that falls due at `refresh_at`.
    fn is_live(&self, refresh_at: i64, now: i64) -> bool {
        self.refresh_at == refresh_at && now < self.claimed_until
    }
}

// The key of the claim marker for a data endpoint's edge cache entry.
fn claim_key_uri(uri: &Uri) -> anyhow::Result<Uri> {
    let mut parts = uri.clone().into_parts();
    let path = parts
        .path_and_query
        .as_ref()
        .map_or("/", |path_and_query| path_and_query.path());
    parts.path_and_query = Some(format!("{path}?{CLAIM_KEY_QUERY}").parse()?);
    Ok(Uri::from_parts(parts)?)
}

// Look up the claim marker for a data endpoint's edge cache entry.
async fn get_claim(cache: &Cache, uri: &Uri) -> worker::Result<Option<ClaimMarker>> {
    let claim_uri = claim_key_uri(uri).map_err(|err| worker::Error::RustError(err.to_string()))?;

    let Some(marker) = cache.get(claim_uri.to_string(), false).await? else {
        return Ok(None);
    };

    let headers = marker.headers();

    Ok(
        match (
            header_ms(headers.get(CLAIM_REFRESH_AT_HEADER)?),
            header_ms(headers.get(CLAIMED_UNTIL_HEADER)?),
        ) {
            (Some(refresh_at), Some(claimed_until)) => Some(ClaimMarker {
                refresh_at,
                claimed_until,
            }),
            _ => None,
        },
    )
}

// What to do about claiming the refresh of an edge cache entry, going by its refresh time and
// whatever claim is already on it.
#[derive(Debug, PartialEq, Eq)]
enum ClaimDecision {
    // Claim the entry that falls due at `refresh_at`, until `claimed_until` (both as epoch
    // milliseconds).
    Claim { refresh_at: i64, claimed_until: i64 },

    // Leave the refresh to someone else, logging why under this `refresh-skipped/` ID.
    Skip(log::Id),
}

fn decide_claim(now: i64, refresh_at: i64, claim: Option<ClaimMarker>) -> ClaimDecision {
    if now < refresh_at {
        return ClaimDecision::Skip(log::Id::RefreshSkippedRefreshedSince);
    }

    if claim.is_some_and(|claim| claim.is_live(refresh_at, now)) {
        return ClaimDecision::Skip(log::Id::RefreshSkippedClaimed);
    }

    ClaimDecision::Claim {
        refresh_at,
        claimed_until: now + REFRESH_CLAIM_DURATION.as_millis() as i64,
    }
}

// Claim the refresh of an edge cache entry that's due for one, or that's missing, so that other
// isolates in this datacenter don't start their own. Returns whether the caller should go ahead
// with the refresh.
//
// Every isolate that gets a hit on an entry once it falls due starts a refresh, until one of them
// replaces the entry. They all share the edge cache, so one refresh would do for all of them. But
// replacing the entry means waiting on the refresh coordinator, and in the meantime, every other
// isolate in the datacenter getting a hit calls it too. In load testing, that was over a thousand
// calls per endpoint per refresh, all at once, and the coordinator rejected a third of them as
// overloaded.
//
// So before calling the coordinator, the isolate puts a claim marker in the edge cache, under its
// own key next to the entry (see `claim_key_uri`). A hit on a claimed entry doesn't start a
// refresh, which narrows the window in which other isolates pile on from a coordinator round trip
// down to the time it takes to write the marker.
//
// The marker is tiny on purpose. Claims used to be written onto the entry itself, which meant
// reading back and rewriting its whole body, and in load testing, that took long enough that only
// about one isolate in nineteen that got as far as checking for a claim found one. The marker
// also leaves the entry alone, so a claim can't put back a stale copy over an entry that another
// isolate replaced in the meantime.
//
// A missing entry needs the same protection. When it's expired or been purged, every request in
// the datacenter misses it, and every isolate that gets one starts a refresh from the persistent
// cache. In load testing, that was a few hundred calls to the coordinator per endpoint at start-up,
// all at once, each for the whole body. The same happens after an announcement, when the
// announcements entry is purged everywhere and every open app refetches it on the push, and after
// a config edit, which purges every entry for the environment. So a missing entry is claimed too,
// under `MISSING_ENTRY_REFRESH_AT`.
//
// Callers wait a random moment before calling this (see `store::refresh_ahead` and the persistent
// cache path in `get_data!`), so that isolates that started at the same moment check for a claim
// one after another rather than all at once.
//
// The edge cache has no compare-and-swap, so this is best effort. Isolates that check before the
// marker lands still call the coordinator.
pub async fn claim_data_cdn_cache_refresh(cache: &Cache, env_name: &EnvName, uri: Uri) -> bool {
    let result = async {
        // Read the entry again, rather than going by the hit that started this refresh. It may
        // well have been replaced while the caller waited.
        let (cached, claim) =
            futures::join!(cache.get(uri.to_string(), false), get_claim(cache, &uri));

        // An entry without a refresh time predates refresh-ahead. Treat it like a missing one;
        // either way, the refresh writes a new entry.
        let refresh_at = match cached? {
            Some(cached) => header_ms(cached.headers().get(REFRESH_AT_HEADER)?)
                .unwrap_or(MISSING_ENTRY_REFRESH_AT),
            None => MISSING_ENTRY_REFRESH_AT,
        };

        Ok::<_, worker::Error>(decide_claim(now_ms(), refresh_at, claim?))
    }
    .await;

    match result {
        Ok(ClaimDecision::Claim {
            refresh_at,
            claimed_until,
        }) => {
            // This logs its own failure, and if it fails, we go ahead anyway, as before.
            put_claim(cache, env_name, &uri, refresh_at, claimed_until).await;

            log::log(log::Message {
                id: log::Id::EdgeCacheClaim,
                env: env_name.into(),
                msg: &format!("Claimed the refresh of `{}` in the edge cache.", uri),
            });

            true
        }
        Ok(ClaimDecision::Skip(id)) => {
            let reason = match id {
                log::Id::RefreshSkippedRefreshedSince => "it's been refreshed since",
                log::Id::RefreshSkippedClaimed => "another isolate has already claimed it",
                _ => "someone else has it covered",
            };

            // The caller logs the generic `refresh-skipped` when it abandons the refresh.
            log::log(log::Message {
                id,
                env: env_name.into(),
                msg: &format!("Not refreshing `{}`: {}.", uri, reason),
            });

            false
        }
        Err(err) => {
            log::warn(log::Message {
                id: log::Id::EdgeCacheClaimFailed,
                env: env_name.into(),
                msg: &format!(
                    "Failed to claim the refresh of `{}` in the edge cache. Refreshing anyway: {}",
                    uri, err
                ),
            });

            true
        }
    }
}

// Write the claim marker for a data endpoint's edge cache entry.
async fn put_claim(
    cache: &Cache,
    env_name: &EnvName,
    uri: &Uri,
    refresh_at: i64,
    claimed_until: i64,
) {
    let marker = (|| -> anyhow::Result<_> {
        let claim_uri = claim_key_uri(uri)?;

        // The body is never read; it's only there so the cache has something to store.
        let mut marker = worker::Response::ok("claim")?;
        let headers = marker.headers_mut();
        headers.set(CLAIM_REFRESH_AT_HEADER, &refresh_at.to_string())?;
        headers.set(CLAIMED_UNTIL_HEADER, &claimed_until.to_string())?;

        Ok((claim_uri, marker))
    })();

    match marker {
        // The marker only needs to outlive the claim. Kept any longer, it does no harm: it's
        // ignored once the claim runs out.
        Ok((claim_uri, marker)) => {
            put_cdn_cache(
                cache,
                env_name.clone(),
                REFRESH_CLAIM_DURATION,
                claim_uri,
                marker,
            )
            .await
        }
        Err(err) => {
            log::error(log::Message {
                id: log::Id::EdgeCacheWriteFailed,
                env: env_name.into(),
                msg: &format!("Failed building the claim marker for `{}`: {}", uri, err),
            });
        }
    }
}

// Put a response for a data endpoint in the edge cache, set up to be refreshed ahead of expiry.
//
// If the entry simply expired at its TTL, every request in the datacenter would miss the edge cache
// until a refresh against NocoDB finished, taking the expensive path through the persistent cache
// and coming back stale. Instead, we keep the entry for `REFRESH_AHEAD_GRACE` past its TTL and
// stamp it with when the TTL runs out. A hit after that point is still served (re-marked stale),
// but starts a background refresh (see `store::refresh_ahead`), so under steady traffic the entry
// is replaced before it ever expires.
//
// The entry falls due `ttl` after the data was fetched from NocoDB (`fetched_at_ms`), not `ttl`
// after we write it. That keeps "this entry is due" in step with "the refresh coordinator's copy
// is older than the TTL", so a refresh started by a due entry always gets newer data. Otherwise
// an organizer's edit could take up to twice the TTL to show up.
//
// `source_hash` is the hash of the coordinator snapshot the response was built from, if known. See
// `DataCacheHit::source_hash`.
pub async fn put_data_cdn_cache(
    cache: &Cache,
    env_name: EnvName,
    ttl: Duration,
    fetched_at_ms: i64,
    source_hash: Option<&str>,
    uri: Uri,
    mut response: worker::Response,
) {
    // A sub-second TTL disables edge caching for the environment (see `cache_ttl`). Don't let the
    // grace period switch it back on.
    let retention = if ttl.as_secs() == 0 {
        ttl
    } else {
        ttl + REFRESH_AHEAD_GRACE
    };

    let refresh_at = fetched_at_ms + ttl.as_millis() as i64;

    let result = (|| -> worker::Result<()> {
        let headers = response.headers_mut();

        headers.set(REFRESH_AT_HEADER, &refresh_at.to_string())?;
        headers.set(TTL_HEADER, &ttl.as_millis().to_string())?;

        // Don't leave behind a hash from an entry we're re-stamping if we can't vouch for it.
        match (source_hash, config::version_id()) {
            (Some(hash), Some(version)) => {
                headers.set(SOURCE_HASH_HEADER, hash)?;
                headers.set(VERSION_HEADER, version)?;
            }
            _ => {
                headers.delete(SOURCE_HASH_HEADER)?;
                headers.delete(VERSION_HEADER)?;
            }
        }

        Ok(())
    })();

    if let Err(err) = result {
        log::error(log::Message {
            id: log::Id::EdgeCacheWriteFailed,
            env: (&env_name).into(),
            msg: &format!("Failed putting `{}` in the edge cache.", uri),
        });

        log::error(log::Message {
            id: log::Id::EdgeCacheWriteFailedDataHeaders,
            env: (&env_name).into(),
            msg: &format!(
                "Failed setting headers on data response for the edge cache: {}",
                err
            ),
        });

        return;
    }

    put_cdn_cache(cache, env_name, retention, uri, response).await;
}

// Re-stamp an edge cache entry for a data endpoint with a newer fetch time, without changing its
// body. Used when the refresh coordinator says the data is unchanged since the snapshot the entry
// was built from (`source_hash`), so that the entry stops being due without fetching and
// re-serializing data we already have.
//
// The entry is read back from the edge cache rather than passed in, so a hit doesn't have to copy
// its body on the off chance it's needed. We only re-stamp it if it still holds the snapshot we
// asked about; if another isolate has replaced it in the meantime, or it's expired, we leave it
// alone. Either way, the next request after it falls due starts another refresh.
pub async fn restamp_data_cdn_cache(
    cache: &Cache,
    env_name: EnvName,
    ttl: Duration,
    fetched_at_ms: i64,
    source_hash: &str,
    uri: Uri,
) {
    // Resolves to the copy to put back, or why we're leaving the entry alone.
    let result = async {
        let Some(cached) = cache.get(uri.to_string(), false).await? else {
            return Ok::<_, worker::Error>(Err("it's no longer in the edge cache"));
        };

        // Check the version too, so that during a gradual deployment we can't take over an entry
        // another version built and vouch for its body as ours.
        if cached.headers().get(SOURCE_HASH_HEADER)?.as_deref() != Some(source_hash)
            || cached.headers().get(VERSION_HEADER)?.as_deref() != config::version_id()
        {
            return Ok(Err("it's been replaced since the refresh started"));
        }

        Ok(Ok(copy_cached(cached).await?))
    }
    .await;

    match result {
        Ok(Ok(response)) => {
            put_data_cdn_cache(
                cache,
                env_name.clone(),
                ttl,
                fetched_at_ms,
                Some(source_hash),
                uri.clone(),
                response,
            )
            .await;

            log::log(log::Message {
                id: log::Id::RefreshSucceededEdgeCacheRestamp,
                env: (&env_name).into(),
                msg: &format!(
                    "Re-stamped `{}` in the edge cache; the data is unchanged.",
                    uri
                ),
            });
        }
        Ok(Err(reason)) => {
            log::log(log::Message {
                id: log::Id::RefreshSucceededEdgeCacheRestampSkipped,
                env: (&env_name).into(),
                msg: &format!("Not re-stamping `{}` in the edge cache: {}.", uri, reason),
            });
        }
        Err(err) => {
            log::error(log::Message {
                id: log::Id::RefreshSucceededEdgeCacheRestampFailed,
                env: (&env_name).into(),
                msg: &format!("Failed to re-stamp `{}` in the edge cache: {}", uri, err),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUE_AT: i64 = 100_000;

    fn claim(refresh_at: i64, claimed_until: i64) -> ClaimMarker {
        ClaimMarker {
            refresh_at,
            claimed_until,
        }
    }

    #[test]
    fn decide_claim_claims_a_due_unclaimed_entry() {
        let now = DUE_AT + 1_000;

        assert_eq!(
            decide_claim(now, DUE_AT, None),
            ClaimDecision::Claim {
                refresh_at: DUE_AT,
                claimed_until: now + REFRESH_CLAIM_DURATION.as_millis() as i64,
            }
        );
    }

    #[test]
    fn decide_claim_takes_over_an_expired_claim() {
        let now = DUE_AT + 10_000;

        assert!(matches!(
            decide_claim(now, DUE_AT, Some(claim(DUE_AT, now - 1))),
            ClaimDecision::Claim { .. }
        ));
    }

    #[test]
    fn decide_claim_skips_an_entry_claimed_by_someone_else() {
        let now = DUE_AT + 1_000;

        assert!(matches!(
            decide_claim(now, DUE_AT, Some(claim(DUE_AT, now + 1))),
            ClaimDecision::Skip(log::Id::RefreshSkippedClaimed)
        ));
    }

    #[test]
    fn decide_claim_ignores_a_live_claim_on_an_entry_since_replaced() {
        // The claim was on the previous entry, which fell due earlier. It hasn't run out yet, but
        // the entry it covered is gone, so it mustn't hold up the refresh of this one.
        let previous_due_at = DUE_AT - 5_000;
        let now = DUE_AT + 1_000;

        assert!(matches!(
            decide_claim(now, DUE_AT, Some(claim(previous_due_at, now + 1))),
            ClaimDecision::Claim { .. }
        ));
    }

    #[test]
    fn decide_claim_skips_an_entry_refreshed_in_the_meantime() {
        assert!(matches!(
            decide_claim(DUE_AT - 1, DUE_AT, None),
            ClaimDecision::Skip(log::Id::RefreshSkippedRefreshedSince)
        ));
    }

    #[test]
    fn decide_claim_claims_a_missing_entry() {
        let now = DUE_AT;

        assert_eq!(
            decide_claim(now, MISSING_ENTRY_REFRESH_AT, None),
            ClaimDecision::Claim {
                refresh_at: MISSING_ENTRY_REFRESH_AT,
                claimed_until: now + REFRESH_CLAIM_DURATION.as_millis() as i64,
            }
        );
    }

    #[test]
    fn decide_claim_skips_a_missing_entry_claimed_by_someone_else() {
        let now = DUE_AT;

        assert!(matches!(
            decide_claim(
                now,
                MISSING_ENTRY_REFRESH_AT,
                Some(claim(MISSING_ENTRY_REFRESH_AT, now + 1))
            ),
            ClaimDecision::Skip(log::Id::RefreshSkippedClaimed)
        ));
    }

    #[test]
    fn a_claim_on_a_missing_entry_does_not_cover_a_real_one() {
        // The claimer has since written the entry, and it's fallen due already. The claim on the
        // missing entry hasn't run out, but it mustn't hold up the refresh of the real one.
        let now = DUE_AT + 1_000;

        assert!(matches!(
            decide_claim(now, DUE_AT, Some(claim(MISSING_ENTRY_REFRESH_AT, now + 1))),
            ClaimDecision::Claim { .. }
        ));
    }

    #[test]
    fn claim_key_differs_from_the_entry_key() {
        let uri: Uri = "https://api.fanjam.live/apps/abc/events".parse().unwrap();
        let claim_uri = claim_key_uri(&uri).unwrap();

        assert_eq!(
            claim_uri.to_string(),
            "https://api.fanjam.live/apps/abc/events?refresh-claim"
        );

        // Requests can never produce the claim key as their cache key.
        assert_eq!(cache_key_uri(&claim_uri).unwrap(), uri);
    }

    #[test]
    fn claims_are_well_short_of_the_grace_period() {
        assert!(REFRESH_CLAIM_DURATION * 3 <= REFRESH_AHEAD_GRACE);
    }
}

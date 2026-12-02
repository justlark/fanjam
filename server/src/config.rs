use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Context;
use base64::prelude::*;
use worker::Env;

use crate::auth;
use crate::cf;
use crate::log;
use crate::neon;
use crate::push;
use crate::stars;

struct Config {
    base_domain: String,
    client_domain: String,
    api_domain: String,
    cloudflare_api_token: cf::ApiToken,
    cloudflare_zone_id: cf::ZoneId,
    cloudflare_account_id: cf::AccountId,
    // The Analytics Engine dataset that attendee schedule changes are written to.
    star_analytics_dataset: String,
    // The key for hashing sync codes into anonymous schedule IDs.
    star_analytics_key: stars::StarAnalyticsKey,
    admin_api_token: auth::ApiToken,
    neon_api_token: neon::ApiToken,
    neon_org_id: String,
    neon_default_branch_name: String,
    noco_default_cdn_cache_ttl_millis: u32,
    r2_asset_cache_ttl_seconds: u32,
    use_refresh_coordinator: bool,
    refresh_coordinator_location: String,
    noco_fetch_timeout_seconds: u32,
    // `None` if the VAPID secret for Web Push hasn't been set up. This
    // isn't a fatal error; it just means push notifications won't work.
    vapid: Option<push::VapidKey>,
    noco_webhook_token: Option<auth::ApiToken>,
    // The ID of the Worker version that's running. `None` if the version metadata binding isn't
    // configured, which turns off conditional refreshes (see `cache::put_data_cdn_cache`).
    version_id: Option<String>,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

pub fn init(env: &Env) -> anyhow::Result<()> {
    // Building the config requires deriving the VAPID public key, which isn't cheap when it needs
    // to happen on every request. We only need to build the config once per isolate.
    if CONFIG.get().is_some() {
        return Ok(());
    }

    CONFIG
        .set(Config {
            base_domain: env.var("BASE_DOMAIN")?.to_string(),
            client_domain: env.var("CLIENT_DOMAIN")?.to_string(),
            api_domain: env.var("API_DOMAIN")?.to_string(),
            cloudflare_api_token: env.secret("CLOUDFLARE_API_TOKEN")?.to_string().into(),
            cloudflare_zone_id: env.secret("CLOUDFLARE_ZONE_ID")?.to_string().into(),
            cloudflare_account_id: env.var("CLOUDFLARE_ACCOUNT_ID")?.to_string().into(),
            star_analytics_dataset: env.var("STAR_ANALYTICS_DATASET")?.to_string(),
            star_analytics_key: parse_star_analytics_key(
                &env.secret("STAR_ANALYTICS_KEY")?.to_string(),
            )?,
            admin_api_token: env
                .secret("ADMIN_API_TOKEN")?
                .to_string()
                .as_str()
                .try_into()?,
            neon_api_token: env.secret("NEON_API_TOKEN")?.to_string().into(),
            neon_org_id: env.secret("NEON_ORG_ID")?.to_string(),
            neon_default_branch_name: env.secret("NEON_DEFAULT_BRANCH_NAME")?.to_string(),
            noco_default_cdn_cache_ttl_millis: env
                .var("NOCO_DEFAULT_CDN_CACHE_TTL_MILLIS")?
                .to_string()
                .parse()?,
            r2_asset_cache_ttl_seconds: env
                .var("R2_ASSET_CACHE_TTL_SECONDS")?
                .to_string()
                .parse()?,
            use_refresh_coordinator: env.var("USE_REFRESH_COORDINATOR")?.to_string().parse()?,
            refresh_coordinator_location: env.var("REFRESH_COORDINATOR_LOCATION")?.to_string(),
            noco_fetch_timeout_seconds: env
                .var("NOCO_FETCH_TIMEOUT_SECONDS")?
                .to_string()
                .parse()?,
            vapid: init_vapid(env),
            noco_webhook_token: env
                .secret("NOCO_WEBHOOK_TOKEN")
                .ok()
                .and_then(|s| auth::ApiToken::try_from(s.to_string().as_str()).ok()),
            version_id: env
                .get_binding::<worker::WorkerVersionMetadata>("CF_VERSION_METADATA")
                .ok()
                .map(|metadata| metadata.id())
                .filter(|id| !id.is_empty()),
        })
        .ok();

    Ok(())
}

fn parse_star_analytics_key(encoded: &str) -> anyhow::Result<stars::StarAnalyticsKey> {
    let raw = BASE64_STANDARD
        .decode(encoded)
        .context("failed to decode star analytics key")?;

    if raw.len() != blake3::KEY_LEN {
        anyhow::bail!("STAR_ANALYTICS_KEY must be {} bytes.", blake3::KEY_LEN);
    }

    Ok(raw.into())
}

fn init_vapid(env: &Env) -> Option<push::VapidKey> {
    let private_key = env.secret("VAPID_PRIVATE_KEY").ok()?.to_string();
    if private_key.is_empty() {
        return None;
    }
    let subject = env.var("VAPID_SUBJECT").ok()?.to_string();
    push::VapidKey::from_base64url(&private_key, subject)
        .inspect_err(|e| {
            log::warn(log::Message {
                id: log::Id::ConfigVapidKeyInvalid,
                env: log::EnvRef::Global,
                msg: &format!("VAPID key is invalid; push notifications are disabled: {e}"),
            })
        })
        .ok()
}

fn get_config() -> &'static Config {
    CONFIG.get().expect("config not initialized")
}

pub fn base_domain() -> &'static str {
    get_config().base_domain.as_str()
}

pub fn client_domain() -> &'static str {
    get_config().client_domain.as_str()
}

pub fn api_domain() -> &'static str {
    get_config().api_domain.as_str()
}

pub fn vapid_key() -> Option<push::VapidKey> {
    get_config().vapid.clone()
}

pub fn noco_webhook_token() -> Option<auth::ApiToken> {
    get_config().noco_webhook_token.clone()
}

pub fn cloudflare_api_token() -> cf::ApiToken {
    get_config().cloudflare_api_token.clone()
}

pub fn cloudflare_zone_id() -> cf::ZoneId {
    get_config().cloudflare_zone_id.clone()
}

pub fn cloudflare_account_id() -> cf::AccountId {
    get_config().cloudflare_account_id.clone()
}

pub fn star_analytics_dataset() -> &'static str {
    get_config().star_analytics_dataset.as_str()
}

pub fn star_analytics_key() -> stars::StarAnalyticsKey {
    get_config().star_analytics_key.clone()
}

pub fn admin_api_token() -> auth::ApiToken {
    get_config().admin_api_token.clone()
}

pub fn neon_api_token() -> neon::ApiToken {
    get_config().neon_api_token.clone()
}

pub fn neon_org_id() -> String {
    get_config().neon_org_id.clone()
}

pub fn neon_default_branch_name() -> neon::BranchName {
    get_config().neon_default_branch_name.clone().into()
}

pub fn noco_default_cdn_cache_ttl() -> Duration {
    Duration::from_millis(get_config().noco_default_cdn_cache_ttl_millis.into())
}

pub fn r2_asset_cache_ttl() -> Duration {
    Duration::from_secs(get_config().r2_asset_cache_ttl_seconds.into())
}

pub fn use_refresh_coordinator() -> bool {
    get_config().use_refresh_coordinator
}

pub fn refresh_coordinator_location() -> String {
    get_config().refresh_coordinator_location.clone()
}

pub fn noco_fetch_timeout() -> Duration {
    Duration::from_secs(get_config().noco_fetch_timeout_seconds.into())
}

pub fn version_id() -> Option<&'static str> {
    get_config().version_id.as_deref()
}

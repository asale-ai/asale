//! Publisher session wiring (spec §5/§9). Bridges the pure `asale-client-core`
//! wsrelay client to this app's encrypted secret store, local store, and server REST:
//!
//!   - `ConfigSource`   registers the device with the server → device_token,
//!                      resolving fresh credentials on every (re)connect.
//!   - `SupplySource`   builds the supply declaration from imported accounts and
//!                      their real rolling-window quota (plan cap − local usage).
//!   - `TokenProvider`  hands the executor the upstream bearer token, read from
//!                      the encrypted secret store only at injection time (never
//!                      persisted elsewhere, never leaves the device — §5.4/§10.1).
//!   - `RecordSink`     writes per-task metering into `provider_records` (§8).
//!
//! Plus the token-refresh loop (§3.4) that proactively renews access tokens.

use crate::keychain;
use crate::state::AppState;
use asale_client_core::discovery::{self, RefreshedToken, ToolAdapter};
use asale_client_core::protocol::{SupplyItem, Usage};
use asale_protocol::ids::{Modality, Vendor};
use asale_protocol::providers::CUSTOM_WINDOW_TOKENS;
use asale_client_core::store::LocalStore;
use asale_client_core::{
    spawn_publisher, AccountPool, AccountRuntime, ConfigSource, LeasedToken, PauseReason, PublisherDeps,
    PublisherHandle, Provider, RecordSink, SupplySource, TaskOutcome, TokenProvider, UpstreamErrorKind, Wire,
    WsConfig,
};
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

// ── Sellable model catalog (server-authoritative) ──────────────────────────

/// Settings key holding the last seller catalog and price snapshot.
const CATALOG_KEY: &str = "sellable_catalog";

/// When the tradable set last moved. Read as a floor on how old a derived
/// per-account listing may be — see [`endpoint_models`].
const CATALOG_CHANGED_KEY: &str = "sellable_catalog_changed_at";

/// How stale the cached catalog may get before it is pulled again. An operator
/// enabling a model on the server should reach sellers within a coffee break,
/// not at the next restart.
const CATALOG_TTL: i64 = 600;

/// How stale the market's prices may get before they are pulled again.
///
/// The server reprices once a minute, and the price is what decides whether an
/// account's band is satisfied — so this is the resolution at which a lane can
/// react to the market at all. It is a much cheaper read than the catalog above
/// (`/market/ratios` is one Postgres query and no Redis), which is why the two
/// have separate clocks rather than one pull doing both.
const PRICE_TTL: i64 = 60;

/// What this device may advertise, per local provider, as of `fetched_at`, and
/// what the market currently pays for it.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq)]
struct SellableCatalog {
    #[serde(default)]
    source: String,
    #[serde(default)]
    catalog_tag: Option<String>,
    #[serde(default)]
    price_tag: Option<String>,
    fetched_at: i64,
    by_provider: std::collections::BTreeMap<String, Vec<String>>,
    /// What the market pays per model, in whole percent **of** the vendor's
    /// list price (100 = list price). Empty until the first pull; a model
    /// missing from it has no known price, which is not the same as a price of
    /// zero and must never be judged against a band.
    #[serde(default)]
    ratios: std::collections::BTreeMap<String, i32>,
    /// When those prices were read. Kept apart from `fetched_at` because the
    /// two are refreshed on different clocks.
    #[serde(default)]
    priced_at: i64,
    /// The administrator's split price per model, in whole percent of list
    /// price — the line between the open market (which may ask at most one
    /// below it) and the certified segment (which starts at it). A model
    /// missing from the map has no split.
    ///
    /// **Display only.** The gateway applies the cap to whatever this device
    /// declares; nothing here changes a declared price. It is cached so the
    /// sell page can show a floor's *effective* value beside the one the
    /// operator set. It rides the catalog pull rather than the price pull
    /// because `/market/ratios` does not carry it, so it can be ten minutes
    /// behind the server.
    #[serde(default)]
    splits: std::collections::BTreeMap<String, i32>,
}

/// Fallback advertised models, used only until the first successful catalog
/// pull (a fresh install that starts offline would otherwise sell nothing).
///
/// These are native vendor API ids, because the gateway relays the id a
/// consumer asked for verbatim — see `native_model_name` on the server.
fn fallback_models(provider: &str) -> &'static [&'static str] {
    Provider::from_str_opt(provider).map_or(&[][..], |p| asale_protocol::spec(p).fallback_models)
}

/// Model ids a vendor's own API is known to answer to, when that set is
/// narrower than the catalog's.
///
/// The catalog's right-hand slug is OpenRouter's spelling, and for xAI it is
/// not always the vendor's: OpenRouter lists `grok-4.20`, while xAI's own API
/// serves `grok-4.20-0309-reasoning` and `grok-4.20-0309-non-reasoning`.
/// Relaying `grok-4.20` therefore fails *after* the request has been matched,
/// preauthorized and routed — the publisher wears a failure that was never
/// its fault. Rewriting the id would mean guessing which of the two variants a
/// consumer meant, so instead the mismatched rows are simply not advertised.
///
/// DeepSeek is the same problem from the other direction. Its API accepts
/// exactly two model strings — `deepseek-v4-flash` and `deepseek-v4-pro`, each
/// a pointer the vendor moves to its newest re-post ("simply use
/// `deepseek-v4-flash` or `deepseek-v4-pro` to access the latest version",
/// <https://api-docs.deepseek.com/quick_start/models>). The catalog carries far
/// more than that under the same vendor: the dated re-posts the pointers
/// resolve to (`deepseek-v4-flash-0731`), and the whole V3/R1 back catalogue
/// the aggregator can still route elsewhere. All of them are real rows worth
/// pricing — a custom endpoint may well serve them — and none of them is a
/// string a DeepSeek key can send.
///
/// `None` means "advertise whatever the catalog lists", which is the case for
/// every other vendor including Moonshot, whose ids line up exactly.
///
/// Source: the model registry the vendor CLIs ship, read from CLIProxyAPI
/// `internal/registry/models/models.json`.
fn native_models(provider: &str) -> Option<&'static [&'static str]> {
    Provider::from_str_opt(provider).and_then(|p| asale_protocol::spec(p).native_models)
}

/// Catalog vendor (`prices.provider`, an OpenRouter vendor slug) → the local
/// providers whose subscriptions can serve it.
///
/// The mapping itself lives in `asale-protocol` (`Vendor::providers`) because
/// the server's catalog writes those same slugs. Unknown slugs — including
/// OpenRouter's own `~vendor` routing aliases (`claude-opus-latest`) — map to
/// nothing on purpose: they are not ids any vendor API accepts, so relaying one
/// would fail upstream.
fn providers_for_vendor(vendor: &str) -> &'static [Provider] {
    match Vendor::from_str_opt(vendor) {
        Some(v) => v.providers(),
        None => &[],
    }
}

/// The credential families that may advertise a catalog row of this modality.
///
/// A chat subscription relays chat traffic and nothing else: Anthropic's
/// Messages endpoint has no image route, and a Codex bearer offered a
/// text-to-video model would answer 404 after a buyer had already been matched
/// to it. Only the aggregator serves those, so only the aggregator may declare
/// them — which is also what makes the non-text market operator-supplied for
/// now (`ProviderSpec::admin_only`).
///
/// Text is every family's to sell, including the aggregator's, and an
/// unreadable modality is text: a sparse catalog row must not silently remove
/// capacity that has been selling all along.
///
/// A vector is the exception in the other direction. `/embeddings` is an
/// ordinary OpenAI-shaped route and a plain vendor key answers it, so the
/// families `providers::serves_embeddings` names may all declare those rows —
/// which is what makes the embeddings market the first non-text one that is not
/// operator-supplied. Whether a given key really serves a given id is still the
/// vendor's own answer: `vendor_endpoint_models` intersects this with the
/// account's `/models`, so a Model Studio key advertises the embedding models
/// DashScope lists and nothing else.
///
/// The server enforces the same rule on the buy side rather than trusting this
/// one — `gateway::relay::relay_media` denies every family without the route —
/// because a client too old to know the modality reads it as text and would
/// otherwise offer a vector request to a Claude subscription.
fn providers_for_modality(m: Modality) -> Option<&'static [Provider]> {
    match m {
        Modality::Text => None,
        Modality::Embeddings => Some(EMBEDDING_PROVIDERS),
        _ => Some(&[Provider::Openrouter]),
    }
}

/// The families with an `/embeddings` route, in `Provider` order.
const EMBEDDING_PROVIDERS: &[Provider] = &[Provider::Openrouter, Provider::Qwen];

/// What a catalog row produces, from whichever of the two fields the server
/// sent. `output_modalities` is the authority — it is the column the gateway's
/// own routing reads — and the `modality` string is the fallback for a server
/// too old to send it.
fn row_modality(row: &serde_json::Value) -> Modality {
    let outputs: Vec<&str> = row
        .get("output_modalities")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    if !outputs.is_empty() {
        return Modality::of_outputs(&outputs);
    }
    Modality::of_modality_str(row.get("modality").and_then(|v| v.as_str()).unwrap_or_default())
}

/// Models this provider may advertise right now.
///
/// The server's `prices` table is the only authority on what can be traded —
/// `gateway::relay` refuses to relay a model it has no enabled price row for,
/// so anything advertised beyond that list is capacity no consumer can buy.
/// A cached answer is used even when it is empty: "the platform trades nothing
/// this subscription can serve" is a real answer, and falling back to the
/// built-in list there would re-create the very mismatch this replaces.
/// `entitled` narrows the list to what one *account* may ask its upstream for,
/// where that is narrower still than what the vendor's API serves in general
/// (Codex, see [`codex_entitlement`]). `None` means no such limit applies;
/// `Some(&[])` means the account is granted nothing and must advertise nothing —
/// which is why the caller, not this function, decides what an unknown
/// entitlement means.
/// What an endpoint may advertise out of what it serves.
///
/// `chat_only` is a custom endpoint on the OpenAI schema whose host has no
/// `/responses` route. It still lists the responses-only models — an aggregator
/// lists everything it proxies — but it cannot serve one: the moment a buyer's
/// request carries a tool the upstream answers 400, which costs that buyer a
/// turn and this device its reputation. So they are not offered. An endpoint
/// that does have the route offers them there instead
/// (`AccountRuntime::wire_for`).
fn offerable(served: Vec<String>, chat_only: bool) -> Vec<String> {
    match chat_only {
        false => served,
        true => served.into_iter().filter(|m| !asale_client_core::pool::needs_responses_wire(m)).collect(),
    }
}

fn sellable_models(catalog: &Option<SellableCatalog>, provider: &str, entitled: Option<&[String]>) -> Vec<String> {
    if provider == "gemini" {
        return Vec::new();
    }
    // These credentials require their own model listing. The market catalog
    // alone cannot establish access to a model on those deployments.
    if matches!(provider, "kimi_api" | "antigravity") && entitled.is_none() {
        return Vec::new();
    }
    let listed: Vec<String> = match catalog {
        // A custom endpoint is not tied to one vendor's credential family, so
        // the catalog has no column for it: what it *may* sell is everything the
        // platform trades, and what it *can* sell is narrowed by the endpoint's
        // own model list, which arrives as `entitled` below.
        //
        // Alibaba's Model Studio is the same shape wearing a vendor's name. One
        // key there serves DeepSeek, Kimi, GLM and the rest alongside Alibaba's
        // own models, so filing it under `qwen/*` — the vendor its *credential*
        // belongs to — hid every model it resells. Each of those keeps the
        // vendor the catalog files it under, so a DeepSeek model sold through a
        // Model Studio key is still a DeepSeek row on the board; only the lane's
        // credential family is `qwen`. What stops this widening into models the
        // key cannot serve is the same thing that stops it for a custom
        // endpoint: `entitled` is the vendor's own `/models`.
        Some(c) if provider != "antigravity" && Provider::from_str_opt(provider).is_some_and(asale_protocol::providers::resells_other_vendors) => {
            let mut all: Vec<String> = c.by_provider.values().flatten().cloned().collect();
            all.sort();
            all.dedup();
            all
        }
        Some(c) => c.by_provider.get(provider).cloned().unwrap_or_default(),
        // A custom endpoint has no built-in model set to fall back on — its
        // models are whatever its operator's endpoint serves — so before the
        // first catalog pull it advertises nothing rather than guessing.
        None => fallback_models(provider).iter().map(|s| s.to_string()).collect(),
    };
    let listed: Vec<String> = match entitled {
        Some(granted) => listed.into_iter().filter(|m| granted.contains(m)).collect(),
        None => listed,
    };
    let listed: Vec<String> = listed.into_iter().filter(|m| {
        !Provider::from_str_opt(provider)
            .is_some_and(|p| asale_protocol::providers::retired_native_model(p, m))
    }).collect();
    match native_models(provider) {
        Some(native) => listed.into_iter().filter(|m| native.contains(&m.as_str())).collect(),
        None => listed,
    }
}

/// Settings key holding one Codex account's entitled slugs.
fn codex_entitlement_key(account_id: &str) -> String {
    format!("codexmodels:{account_id}")
}

/// Settings key holding when this account's last entitlement lookup failed.
fn codex_entitlement_retry_key(account_id: &str) -> String {
    format!("codexmodels:failed:{account_id}")
}

/// How stale a cached entitlement may get. The set changes when OpenAI ships a
/// Codex release or the owner's plan changes, so an hour is soon enough — and
/// it keeps this off the hot path of the periodic pool rebuild.
const CODEX_ENTITLEMENT_TTL: i64 = 3600;

/// How long a *failed* lookup suppresses the next attempt.
///
/// The sell page rebuilds the pool on every `list_accounts` / `list_lanes`, so
/// on a network that cannot reach the Codex backend at all, every render used to
/// add one more upstream call that had to time out before the page could finish
/// — which is what the user sees as a sell page stuck on its skeleton. A minute
/// is short enough that a proxy coming up is picked up promptly, and long enough
/// that the UI stops paying for the outage.
const CODEX_ENTITLEMENT_RETRY_BACKOFF: i64 = 60;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct CodexEntitlement {
    fetched_at: i64,
    models: Vec<String>,
    #[serde(default)]
    plan: Option<String>,
    #[serde(default)]
    client_version: String,
}

impl CodexEntitlement {
    fn is_fresh(&self, now: i64, plan: Option<&str>, client_version: &str) -> bool {
        // Older builds could write an empty list after a malformed response.
        // Recheck empty results soon, without advertising unconfirmed models.
        let ttl = if self.models.is_empty() { CODEX_ENTITLEMENT_RETRY_BACKOFF } else { CODEX_ENTITLEMENT_TTL };
        self.plan.as_deref() == plan && self.client_version == client_version && now - self.fetched_at < ttl
    }
}

/// The slugs this Codex account may ask its upstream for.
///
/// A ChatGPT subscription is entitled to a per-account, per-plan slice of
/// OpenAI's models, and the Codex backend refuses everything outside it with
/// `400 … "is not supported when using Codex with a ChatGPT account"` — so the
/// catalog alone is not enough to know what this account can sell. Asking the
/// account itself is the only way (`discovery::codex_servable_models`).
///
/// An empty answer is returned as such, and the caller advertises nothing for
/// this account: relaying a slug the upstream will refuse costs the consumer a
/// failed turn and this device a reputation hit, so silence is the better trade.
/// A failed *call* is different from an empty answer — the last successful list
/// is kept however old it is, because a network blip must not take a working
/// publisher off the market.
async fn codex_entitlement(store: &LocalStore, tool: &asale_client_core::store::ToolRow) -> Vec<String> {
    // This starts a version lookup in the background if needed. The catalog
    // is version-gated, so even a recent answer can miss models once npm resolves.
    let client_version = asale_client_core::executor::codex_cli_version();
    let key = codex_entitlement_key(&tool.account_id);
    let cached: Option<CodexEntitlement> = store
        .get_setting(&key)
        .await
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok());
    if let Some(c) = &cached {
        let plan = resolve_plan(store, tool).await;
        if c.is_fresh(now_secs(), plan.as_deref(), &client_version) {
            return c.models.clone();
        }
    }
    let stale = cached.map(|c| c.models).unwrap_or_default();
    let retry_key = codex_entitlement_retry_key(&tool.account_id);
    let failed_at = store
        .get_setting(&retry_key)
        .await
        .ok()
        .flatten()
        .and_then(|raw| raw.parse::<i64>().ok())
        .unwrap_or(0);
    if now_secs() - failed_at < CODEX_ENTITLEMENT_RETRY_BACKOFF {
        return stale;
    }
    // Refresh *behind* the answer, never in front of it. This runs inside
    // `rebuild_pool`, which every page load and every switch flip awaits, and
    // the lookup takes ~15s to time out wherever the Codex backend is
    // unreachable — which is what froze the Buy page's toggle for 20s after it
    // was switched off. The backoff marker is written before the task starts,
    // so the rebuilds that follow within the minute do not each spawn their own
    // lookup; a success clears it. The caller gets the last good list (or none
    // on a first run, and the next rebuild has it).
    let _ = store.set_setting(&retry_key, &now_secs().to_string()).await;
    let (bg, tool) = (store.clone(), tool.clone());
    // Off the request path, so it may wait for npm: probing as the built-in
    // version on a cold start would hide every newer model for the cache's life.
    tokio::spawn(async move {
        let client_version = asale_client_core::executor::codex_cli_version_fresh().await;
        refresh_codex_entitlement(&bg, &tool, client_version).await
    });
    stale
}

/// Ask the account which slugs it may serve and cache the answer. Runs off the
/// request path — see `codex_entitlement`.
async fn refresh_codex_entitlement(store: &LocalStore, tool: &asale_client_core::store::ToolRow, client_version: String) {
    let plan = resolve_plan(store, tool).await;
    let Some(token) = keychain::get(&tool.keychain_ref).ok().flatten() else {
        tracing::warn!(account = %tool.account_id, "codex entitlement: no token in the secret store");
        return;
    };
    let upstream_id = store
        .get_setting(&upstream_acct_key(&tool.provider, &tool.account_id))
        .await
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
        .or_else(|| asale_client_core::executor::chatgpt_account_id(&token))
        .unwrap_or_default();
    let http = asale_client_core::http::for_subscription(&tool.sell_proxy);
    match asale_client_core::discovery::codex_servable_models_for_version(&http, &token, &upstream_id, &client_version).await {
        Ok(models) => {
            let key = codex_entitlement_key(&tool.account_id);
            let known: Option<CodexEntitlement> =
                store.get_setting(&key).await.ok().flatten().and_then(|raw| serde_json::from_str(&raw).ok());
            let fresh = CodexEntitlement { fetched_at: now_secs(), models, plan, client_version };
            if known.as_ref().map(|c| &c.models) != Some(&fresh.models) {
                tracing::info!(account = %tool.account_id, client_version = %fresh.client_version, "codex account serves {:?}", fresh.models);
            }
            if let Ok(raw) = serde_json::to_string(&fresh) {
                let _ = store.set_setting(&key, &raw).await;
            }
            let _ = store.set_setting(&codex_entitlement_retry_key(&tool.account_id), "0").await;
        }
        // The backoff marker the caller wrote stays as it is: a failed lookup
        // suppresses the next attempt for a minute, exactly as before.
        Err(e) => tracing::warn!(account = %tool.account_id, "codex entitlement lookup failed: {e}"),
    }
}

/// Raw entitlement cache: index against the current market on each publication.
/// This keeps newly priced models available without another vendor round trip.
#[derive(serde::Serialize, serde::Deserialize)]
struct AntigravityListing {
    fetched_at: i64,
    account: asale_client_core::antigravity::Account,
}

pub async fn save_antigravity_listing(store: &LocalStore, account_id: &str, account: &asale_client_core::antigravity::Account) -> anyhow::Result<()> {
    let listing = AntigravityListing { fetched_at: now_secs(), account: account.clone() };
    store.set_setting(&format!("antigravity_models:{account_id}"), &serde_json::to_string(&listing)?).await?;
    Ok(())
}

async fn record_antigravity_refresh(store: &LocalStore, account_id: &str, result: anyhow::Result<asale_client_core::antigravity::Account>) {
    match result {
        Ok(account) => {
            // Logged here, once per refresh, rather than on every pool rebuild.
            let tradable: Vec<String> = load_catalog(store).await
                .and_then(|c| c.by_provider.get("antigravity").cloned()).unwrap_or_default();
            let aliases = antigravity_aliases(&account, &tradable);
            let served = account.served_ids();
            tracing::info!(
                account = %account_id,
                "antigravity serves {} models ({} retired ids rerouted), {} sellable {:?}; unmatched {:?}",
                account.models.len(), account.deprecated.len(), aliases.len(), aliases,
                unmatched_ids(&served, &index_custom_models(&served, &tradable))
            );
            let _ = save_antigravity_listing(store, account_id, &account).await;
        }
        Err(error) => {
            // Transient outages can retain the last known catalog; an explicit
            // client rejection cannot. Otherwise old supply stays advertised.
            if error.to_string().contains("UNSUPPORTED_CLIENT") {
                let empty = asale_client_core::antigravity::Account::default();
                let _ = save_antigravity_listing(store, account_id, &empty).await;
            }
            if let Some(upstream) = error.downcast_ref::<asale_client_core::antigravity::ApiError>() {
                if upstream.status == 429 {
                    let now = now_secs();
                    let retry = upstream.reset_at.filter(|&at| at > now)
                        .unwrap_or(now + asale_client_core::pool::COOLDOWN_RATE_LIMIT_SECS);
                    let _ = store.set_setting(&antigravity_retry_key(account_id), &retry.to_string()).await;
                }
            }
            tracing::warn!(account = %account_id, "Antigravity entitlement refresh failed: {error}");
        }
    }
}

fn antigravity_retry_key(account_id: &str) -> String {
    format!("antigravity_models_retry:{account_id}")
}

pub(crate) async fn antigravity_quota_route(store: &LocalStore, account_id: &str) -> Option<(String, asale_client_core::http::ProxyPref)> {
    let account = store.list_tools().await.ok()?.into_iter()
        .find(|tool| tool.provider == "antigravity" && tool.account_id == account_id)?;
    let cached = store.get_setting(&format!("antigravity_models:{account_id}")).await.ok()??;
    let cached: AntigravityListing = serde_json::from_str(&cached).ok()?;
    let project = asale_client_core::antigravity::project_id(&cached.account.project)?.to_owned();
    Some((project, account.sell_proxy))
}

async fn antigravity_listing(store: &LocalStore, tool: &asale_client_core::store::ToolRow) -> (CustomListing, Option<String>) {
    let cached: Option<AntigravityListing> = store.get_setting(&format!("antigravity_models:{}", tool.account_id)).await.ok().flatten()
        .and_then(|s| serde_json::from_str(&s).ok());
    let now = now_secs();
    let retry_key = antigravity_retry_key(&tool.account_id);
    let retry = store.get_setting(&retry_key).await.ok().flatten().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    if cached.as_ref().is_none_or(|c| now - c.fetched_at >= 3600) && now >= retry {
        // A marker is persisted before spawning to keep reloads from flooding Google.
        let _ = store.set_setting(&retry_key, &(now + 60).to_string()).await;
        let bg = store.clone();
        let row = tool.clone();
        tokio::spawn(async move {
            let Some(token) = keychain::get(&row.keychain_ref).ok().flatten() else { return };
            let http = asale_client_core::http::for_antigravity(&row.sell_proxy);
            let result = asale_client_core::antigravity::discover(&http, &token).await;
            record_antigravity_refresh(&bg, &row.account_id, result).await;
        });
    }
    let Some(cached) = cached else { return (CustomListing::default(), None) };
    let Some(project) = asale_client_core::antigravity::project_id(&cached.account.project) else {
        return (CustomListing::default(), None);
    };
    let catalog = load_catalog(store).await;
    let tradable: Vec<String> = catalog.as_ref().map(|c| c.by_provider.get("antigravity").cloned().unwrap_or_default()).unwrap_or_default();
    let listing = CustomListing { fetched_at: cached.fetched_at, aliases: antigravity_aliases(&cached.account, &tradable) };
    (listing, Some(project.to_owned()))
}

/// Market id -> upstream model. Retired ids still listed in the catalog's
/// `deprecatedModelIds` are sold under their own market id and sent upstream
/// as their reroute target, as CLIProxyAPI does.
fn antigravity_aliases(account: &asale_client_core::antigravity::Account, tradable: &[String]) -> std::collections::BTreeMap<String, String> {
    let mut aliases = index_custom_models(&account.served_ids(), tradable);
    for upstream in aliases.values_mut() {
        *upstream = account.upstream_id(upstream).to_owned();
    }
    aliases
}

/// The provider id a custom endpoint account is stored under.
pub const CUSTOM_PROVIDER: &str = "custom";

/// Settings key holding one custom account's endpoint.
///
/// The base URL lives beside the account rather than in the `tools` row because
/// it is not a property every account has — every other provider's upstream is
/// the vendor's and is known at compile time.
pub fn custom_base_key(account_id: &str) -> String {
    format!("custombase:{account_id}")
}

/// Settings key holding the dialect one custom endpoint speaks.
///
/// Beside the base URL and for the same reason — it is a property of that one
/// account, not of its provider. Absent (an endpoint connected before the
/// dialect was a choice) reads as [`Wire::Openai`], which is what it was.
pub fn custom_wire_key(account_id: &str) -> String {
    format!("customwire:{account_id}")
}

/// Settings key recording whether one custom endpoint also serves `/responses`.
///
/// Beside the dialect and for the same reason — one endpoint can serve both
/// OpenAI routes, and which models need which is not a property of the account
/// but of the model (`pool::needs_responses_wire`). Absent means nobody has
/// asked yet, which is what triggers the probe below; `0` is an answer.
pub fn custom_responses_key(account_id: &str) -> String {
    format!("customresponses:{account_id}")
}

/// The dialect this custom account's endpoint speaks, as recorded.
pub async fn custom_wire(store: &LocalStore, account_id: &str) -> Wire {
    store
        .get_setting(&custom_wire_key(account_id))
        .await
        .ok()
        .flatten()
        .and_then(|w| Wire::from_str_opt(&w))
        .unwrap_or_default()
}

/// Whether this custom endpoint's host serves the Responses route, as recorded
/// by the probe. Unknown reads as "no": the account keeps the one route it is
/// already known to work on.
pub async fn custom_has_responses(store: &LocalStore, account_id: &str) -> bool {
    store
        .get_setting(&custom_responses_key(account_id))
        .await
        .ok()
        .flatten()
        .is_some_and(|v| v == "1")
}

/// Settings key holding the model list one endpoint account last reported.
/// C8: keyed by provider too — `account_id` is a free-text label, and the same
/// label on a custom endpoint and a Qwen key used to share one cache row.
pub fn custom_models_key(provider: &str, account_id: &str) -> String {
    format!("custommodels:{provider}:{account_id}")
}

/// What one custom endpoint serves, keyed the way the market names it.
///
/// The two spellings are rarely the same. An aggregator lists
/// `anthropic/claude-haiku-4.5`; the platform trades `claude-haiku-4-5`, because
/// that is the id a vendor's own API answers to and the catalog stores the
/// native form (server `catalog::native_model_name`). So the market id is what
/// the lane is declared under and matched on, and the endpoint id is what has to
/// travel in the request body — hence a map rather than a list.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CustomListing {
    pub fetched_at: i64,
    /// market model id -> the id this endpoint knows it by.
    pub aliases: std::collections::BTreeMap<String, String>,
}

impl CustomListing {
    /// The market ids this endpoint can serve, for the catalog intersection.
    fn market_ids(&self) -> Vec<String> {
        self.aliases.keys().cloned().collect()
    }
}

/// The market id for a model as one endpoint spells it.
///
/// Mirrors the server's own normalisation so the two sides agree on what a model
/// is called: the vendor prefix is dropped (the catalog stores the right-hand
/// half), and Anthropic's dotted versions become hyphenated, which is the only
/// vendor whose published id and API id differ that way.
///
/// A plain id with no prefix is already a market id — that is how a vendor's own
/// API and most self-hosted gateways list their models.
fn market_id_of(endpoint_id: &str) -> String {
    match endpoint_id.split_once('/') {
        // `~anthropic` is the catalog's alias row for the same vendor.
        Some((vendor, model)) if vendor.trim_start_matches('~') == "anthropic" => model.replace('.', "-"),
        Some((_, model)) => model.to_string(),
        None => endpoint_id.to_string(),
    }
}

/// The market ids one endpoint id could plausibly be, most literal first.
///
/// Endpoints spell the same model in several ways and none of them is wrong:
/// an aggregator prefixes the vendor (`anthropic/claude-haiku-4.5`), a gateway
/// that fronts one account does not (`claude-haiku-4.5`, `gpt-5.2`), and
/// Anthropic's own published versions are dotted while its API — and therefore
/// the platform's catalog — is hyphenated (`claude-haiku-4-5`).
///
/// Guessing the vendor from the id is what this replaces, and it was wrong in a
/// way that lost a whole family: an unprefixed `claude-opus-4.5` looks like no
/// vendor at all, so the dot rule never fired and every Claude model on such an
/// endpoint failed to match the catalog. Trying the forms and letting the
/// catalog decide needs no guess.
fn market_candidates(endpoint_id: &str) -> Vec<String> {
    let bare = endpoint_id.split_once('/').map(|(_, m)| m).unwrap_or(endpoint_id);
    let mut out = vec![endpoint_id.to_string(), bare.to_string()];
    if bare.contains('.') {
        out.push(bare.replace('.', "-"));
    }
    // And the same forms lowercased, last so a literal match still wins. Model
    // Studio lists the models it resells under the reseller's own casing
    // (`ZHIPU/GLM-5.3`, `MiniMax/MiniMax-M3`) while the catalog — like every
    // vendor's own API — spells them lower. Without this the newest GLM and
    // MiniMax flagships matched nothing and were silently unsellable.
    let lowered: Vec<String> =
        out.iter().map(|c| c.to_lowercase()).filter(|c| !out.contains(c)).collect();
    out.extend(lowered);
    out.dedup();
    out
}

/// Reasoning-effort suffixes an endpoint may append to one model, most capable
/// first. Antigravity lists `gemini-3.8-flash` only as `-high` / `-low` /
/// `-medium` / `-tiered`, while the market trades the bare id; before these were
/// tried the account showed the two 5%-priced flash-lite lanes and hid the
/// models that actually sell.
///
/// The order is also the tie-break when several variants alias one market id:
/// the bare id is what a buyer asked for, so the variant that degrades it least
/// is the one sold under it — and a fixed order keeps the choice stable across
/// rebuilds instead of following the endpoint's listing order.
const EFFORT_SUFFIXES: [&str; 4] = ["-high", "-medium", "-tiered", "-low"];

/// An id the endpoint itself marks as switched off (`gemini-4-argon-disabled`).
/// Mapping it onto the live market id would sell something the vendor has
/// deliberately withheld, so it is never a lane.
fn is_disabled_id(endpoint_id: &str) -> bool {
    endpoint_id.to_ascii_lowercase().ends_with("-disabled")
}

/// Looser spellings, tried only after every endpoint id has had its literal
/// candidates ([`market_candidates`]) — so a model listed under its exact
/// market id always wins over a variant that merely resembles it.
///
/// Returns `(market candidate, preference)`; lower preference wins a collision.
fn loose_candidates(endpoint_id: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for base in market_candidates(endpoint_id) {
        for (rank, suffix) in EFFORT_SUFFIXES.iter().enumerate() {
            if let Some(stripped) = base.strip_suffix(suffix).filter(|s| !s.is_empty()) {
                out.push((stripped.to_string(), rank));
            }
        }
        // The catalog sometimes keeps the preview name for a model the endpoint
        // lists as GA (`gemini-3-flash` vs `gemini-3-flash-preview`). Ranked
        // after every effort variant so it never displaces a closer spelling.
        if !base.ends_with("-preview") {
            out.push((format!("{base}-preview"), EFFORT_SUFFIXES.len()));
        }
    }
    out
}

/// Endpoint ids that ended up in no lane, for the log. Without this an id the
/// client could not match vanished without a trace and the account just looked
/// like it served fewer models.
pub fn unmatched_ids<'a>(
    endpoint_ids: &'a [String],
    aliases: &std::collections::BTreeMap<String, String>,
) -> Vec<&'a str> {
    let used: std::collections::BTreeSet<&str> = aliases.values().map(String::as_str).collect();
    let mut out: Vec<&str> = endpoint_ids.iter().map(String::as_str).filter(|id| !used.contains(id)).collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Index an endpoint's model list by the id the market knows each model as.
///
/// `tradable` is what the platform actually prices — the catalog — and it is
/// the judge: the first candidate spelling that appears in it wins, and an id
/// with no match is left out entirely, because a lane for a model the market
/// does not trade can never earn.
///
/// Before the first catalog pull `tradable` is empty and there is nothing to
/// judge against. The list is kept anyway, under the best guess ([`market_id_of`]),
/// rather than dropped: `sellable_models` intersects with the catalog again once
/// there is one, so a wrong guess costs nothing, while dropping everything would
/// leave a freshly connected endpoint advertising nothing until the next hourly
/// refresh.
///
/// Collisions are real, not hypothetical, and which side wins matters. Model
/// Studio lists the models it resells twice — `glm-5.2` *and* `ZHIPU/GLM-5.2`,
/// `MiniMax-M2.5` *and* `MiniMax/MiniMax-M2.5` — and the two are not
/// interchangeable: the bare id is the product Alibaba hosts, while the
/// prefixed one is a marketplace listing that answers `400 ... product is not
/// activated` until the account subscribes to it separately. Sorting plain
/// ASCII put the uppercase reseller spelling first and picked the id most
/// accounts cannot call.
///
/// So an unprefixed id wins, and ties below that are broken by name, which
/// keeps the choice stable across rebuilds rather than dependent on the
/// endpoint's ordering.
///
/// A second, looser pass follows ([`loose_candidates`]): an effort-suffixed id
/// (`gemini-3.8-flash-high`) or a GA id whose catalog row is the preview name
/// fills a market id nobody claimed literally. Ids the endpoint marks disabled
/// are never indexed.
pub fn index_custom_models(
    endpoint_ids: &[String],
    tradable: &[String],
) -> std::collections::BTreeMap<String, String> {
    let mut sorted: Vec<&String> = endpoint_ids.iter().filter(|id| !is_disabled_id(id)).collect();
    sorted.sort_by_key(|id| (id.contains('/'), id.as_str()));
    let mut out = std::collections::BTreeMap::new();
    let mut unmatched = Vec::new();
    for id in sorted {
        let market = match market_candidates(id).into_iter().find(|c| tradable.iter().any(|t| t == c)) {
            Some(m) => m,
            None if tradable.is_empty() => market_id_of(id),
            None => {
                unmatched.push(id);
                continue;
            }
        };
        out.entry(market).or_insert_with(|| id.clone());
    }
    // Loose pass: best (preference, prefixed?, id) per unclaimed market id, so
    // the winner is decided by rule rather than by which variant came first.
    let mut loose: std::collections::BTreeMap<String, (usize, bool, &String)> = std::collections::BTreeMap::new();
    for id in unmatched {
        for (market, pref) in loose_candidates(id) {
            if out.contains_key(&market) || !tradable.iter().any(|t| *t == market) {
                continue;
            }
            let key = (pref, id.contains('/'), id);
            loose.entry(market).and_modify(|best| if key < *best { *best = key }).or_insert(key);
        }
    }
    for (market, (_, _, id)) in loose {
        out.insert(market, id.clone());
    }
    out
}

/// Every model the platform trades, from the cached catalog. Empty before the
/// first pull, which callers read as "no opinion" rather than "nothing".
async fn tradable_models(store: &LocalStore) -> Vec<String> {
    let Some(c) = load_catalog(store).await else { return Vec::new() };
    let mut all: Vec<String> = c.by_provider.values().flatten().cloned().collect();
    all.sort();
    all.dedup();
    all
}

/// Record what a custom endpoint serves, as of now.
///
/// Called when an endpoint is connected, so the account is sellable from the
/// probe's answer instead of only after the next rebuild goes and asks again.
/// It writes the same cache [`custom_endpoint_models`] reads, so the TTL and the
/// staleness rules stay in one place.
pub async fn store_custom_models(
    store: &LocalStore,
    account_id: &str,
    endpoint_ids: &[String],
) -> anyhow::Result<CustomListing> {
    store_endpoint_models(store, CUSTOM_PROVIDER, account_id, endpoint_ids).await
}

/// The same, for any provider whose accounts each carry their own endpoint.
async fn store_endpoint_models(
    store: &LocalStore,
    provider: &str,
    account_id: &str,
    endpoint_ids: &[String],
) -> anyhow::Result<CustomListing> {
    let tradable = tradable_models(store).await;
    let listing =
        CustomListing { fetched_at: now_secs(), aliases: index_custom_models(endpoint_ids, &tradable) };
    store.set_setting(&custom_models_key(provider, account_id), &serde_json::to_string(&listing)?).await?;
    Ok(listing)
}

/// How stale a custom endpoint's model list may get before it is re-read. The
/// same hour Codex's entitlement uses, for the same reason: the set moves when
/// somebody reconfigures the endpoint, which is not something to ask about on
/// every pool rebuild.
const CUSTOM_MODELS_TTL: i64 = 3600;

/// Whether a cached listing may still be answered from.
///
/// Two clocks, not one: the TTL says how long an endpoint's own model list is
/// assumed to hold, and the floor says the catalog it was indexed against is
/// gone. Either one alone lets a seller wait an hour to offer a model the
/// platform started trading a minute ago.
fn listing_is_fresh(c: &CustomListing, floor: i64, now: i64) -> bool {
    now - c.fetched_at < CUSTOM_MODELS_TTL && c.fetched_at >= floor
}

/// When the tradable set last moved, or 0 before it ever has.
///
/// A listing is the *intersection* of an endpoint's models with the catalog, so
/// it is only as good as the catalog it was indexed against: a model the
/// platform had not started trading yet was dropped outright
/// (`index_custom_models` skips what it cannot match), and no amount of waiting
/// puts it back. Without this the TTL alone decides, and a seller waits up to an
/// hour after a new model lands before their aggregator key can offer it.
async fn catalog_changed_at(store: &LocalStore) -> i64 {
    store
        .get_setting(CATALOG_CHANGED_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// Whatever model list is cached for one account, however stale.
async fn cached_listing(store: &LocalStore, provider: &str, account_id: &str) -> Option<CustomListing> {
    store
        .get_setting(&custom_models_key(provider, account_id))
        .await
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok())
}

/// The models one account's own endpoint currently serves, by market id.
///
/// Cached and refreshed on the same terms as [`codex_entitlement`]: a stale list
/// outlives a failed call, because a network blip must not take a working
/// publisher off the market, while an empty *answer* is taken at face value.
async fn endpoint_models(
    store: &LocalStore,
    tool: &asale_client_core::store::ToolRow,
    base: &str,
    wire: Wire,
) -> CustomListing {
    let cached = cached_listing(store, &tool.provider, &tool.account_id).await;
    let floor = catalog_changed_at(store).await;
    if let Some(c) = &cached {
        if listing_is_fresh(c, floor, now_secs()) {
            return c.clone();
        }
    }
    let stale = || cached.clone().unwrap_or_default();
    let Some(key_value) = keychain::get(&tool.keychain_ref).ok().flatten() else {
        tracing::warn!(account = %tool.account_id, provider = %tool.provider, "no key in the secret store");
        return stale();
    };
    let listed = match lists_every_modality(&tool.provider) {
        true => asale_client_core::discovery::aggregator_endpoint_models(base, &key_value, wire).await,
        false => asale_client_core::discovery::custom_endpoint_models(base, &key_value, wire).await,
    };
    match listed {
        Ok(models) => match store_endpoint_models(store, &tool.provider, &tool.account_id, &models).await {
            Ok(fresh) => {
                if cached.as_ref().map(|c| &c.aliases) != Some(&fresh.aliases) {
                    tracing::info!(
                        account = %tool.account_id,
                        provider = %tool.provider,
                        "endpoint serves {} models ({} usable ids); unmatched {:?}",
                        models.len(),
                        fresh.aliases.len(),
                        unmatched_ids(&models, &fresh.aliases)
                    );
                }
                fresh
            }
            Err(e) => {
                tracing::warn!(account = %tool.account_id, "storing the model list failed: {e}");
                stale()
            }
        },
        Err(e) => {
            tracing::warn!(account = %tool.account_id, provider = %tool.provider, "model lookup failed: {e}");
            stale()
        }
    }
}

/// The models one custom endpoint currently serves. Its host and its dialect
/// are its operator's, so both come out of the account's own settings.
async fn custom_endpoint_models(store: &LocalStore, tool: &asale_client_core::store::ToolRow) -> CustomListing {
    let base = match store.get_setting(&custom_base_key(&tool.account_id)).await.ok().flatten() {
        Some(b) if !b.is_empty() => b,
        _ => {
            tracing::warn!(account = %tool.account_id, "custom account has no base URL recorded");
            return cached_listing(store, &tool.provider, &tool.account_id).await.unwrap_or_default();
        }
    };
    let wire = custom_wire(store, &tool.account_id).await;
    // Backfill for an account connected before the second route was a question.
    // Runs once — the answer, either way, is stored — and only for the schema
    // that has two routes to choose between.
    if wire == Wire::Openai && store.get_setting(&custom_responses_key(&tool.account_id)).await.ok().flatten().is_none() {
        if let Some(key) = keychain::get(&tool.keychain_ref).ok().flatten() {
            let has = asale_client_core::discovery::custom_endpoint_has_responses(&base, &key).await;
            tracing::info!(account = %tool.account_id, "endpoint {} the responses route", if has { "serves" } else { "does not serve" });
            let _ = store.set_setting(&custom_responses_key(&tool.account_id), if has { "1" } else { "0" }).await;
        }
    }
    endpoint_models(store, tool, &base, wire).await
}

/// The models one *vendor* API key may actually ask for, from the vendor's own
/// `/models`.
///
/// The tradable catalog and its reference prices come from OpenRouter, whose
/// `qwen/*` rows are not the set Alibaba serves: of the 50 it prices, 20 are
/// third-party re-hosts DashScope has never answered to under that spelling —
/// `qwen-2.5-72b-instruct` (Alibaba writes `qwen2.5-…`, no hyphen), every
/// `qwen3-vl-*`, `qwen3-coder`, `qwen3-max-thinking`. A lane behind one of those
/// 404s on its first request, which costs a consumer a turn and this device its
/// reputation — the same failure `0066_disable_variant_catalog_ids` was written
/// for.
///
/// So the vendor is the authority on what its key may offer, exactly as a custom
/// endpoint's operator is. A list hardcoded in the table would say the same thing
/// today and would have to be re-released every time Alibaba ships a model.
async fn vendor_endpoint_models(
    store: &LocalStore,
    tool: &asale_client_core::store::ToolRow,
    p: Provider,
) -> CustomListing {
    let spec = asale_protocol::spec(p);
    endpoint_models(store, tool, spec.api_base, spec.wire).await
}

/// Whether this family's `/models` answers with the whole catalogue or only its
/// text half.
///
/// One family needs the difference: OpenRouter serves image, video, speech and
/// transcription models on result sets of their own, and an account probed the
/// ordinary way lists chat models and not one of the things it is connected
/// here to sell.
fn lists_every_modality(provider: &str) -> bool {
    provider == Provider::Openrouter.as_str()
}

/// The cached catalog, or None when nothing has been pulled yet.
async fn load_catalog(store: &LocalStore) -> Option<SellableCatalog> {
    store
        .get_setting(CATALOG_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<SellableCatalog>(&raw).ok())
        .filter(|c| c.fetched_at > 0)
}

// Catalog and prices share one SQLite row. Re-read after acquiring the lock so
// concurrent startup, recovery and publish requests cannot overwrite each other.
static MARKET_REFRESH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn market_record(store: &LocalStore, api_base: &str) -> anyhow::Result<SellableCatalog> {
    use sha2::{Digest, Sha256};
    let source = format!("{:x}", Sha256::digest(api_base.as_bytes()));
    let mut record = store.get_setting(CATALOG_KEY).await?
        .and_then(|raw| serde_json::from_str::<SellableCatalog>(&raw).ok())
        .filter(|c| c.source.is_empty() || c.source == source)
        .unwrap_or_default();
    record.source = source;
    Ok(record)
}

fn fresh_at(timestamp: i64, ttl: i64) -> bool {
    timestamp > 0 && (0..ttl).contains(&now_secs().saturating_sub(timestamp))
}

enum MarketReply {
    Unchanged,
    Rows(Vec<serde_json::Value>, Option<String>),
}

async fn fetch_market(api_base: &str, path: &str, tag: Option<&str>) -> anyhow::Result<MarketReply> {
    use reqwest::{header, StatusCode};
    let http = asale_client_core::http::market();
    let request = |suffix: &str| http.get(format!("{api_base}/api/v1/market/{suffix}"))
        .timeout(Duration::from_secs(20));
    let mut req = request(path);
    if let Some(tag) = tag {
        req = req.header(header::IF_NONE_MATCH, tag);
    }
    let mut res = req.send().await?;
    if res.status() == StatusCode::NOT_MODIFIED && tag.is_some() {
        return Ok(MarketReply::Unchanged);
    }
    // Old deployments have only /models. Never amplify transient failures or
    // rate limits with another, much larger request, or reuse a different URL's tag.
    let legacy = matches!(res.status(), StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED);
    if legacy {
        res = request("models").send().await?;
    }
    anyhow::ensure!(res.status() == StatusCode::OK, "market/{path} returned {}", res.status());
    let tag = res.headers().get(header::ETAG).filter(|_| !legacy)
        .and_then(|v| v.to_str().ok()).map(str::to_owned);
    #[derive(serde::Deserialize)]
    struct List { models: Vec<serde_json::Value> }
    let rows = res.json::<List>().await?.models;
    Ok(MarketReply::Rows(rows, tag))
}

/// Pull the tradable catalog only when due, including on daemon restart.
pub async fn refresh_sellable_catalog(store: &LocalStore, api_base: &str) -> anyhow::Result<bool> {
    let _guard = MARKET_REFRESH.lock().await;
    let mut previous = market_record(store, api_base).await?;
    if fresh_at(previous.fetched_at, CATALOG_TTL) {
        return Ok(false);
    }
    let (rows, tag) = match fetch_market(api_base, "catalog", previous.catalog_tag.as_deref()).await? {
        MarketReply::Unchanged => {
            previous.fetched_at = now_secs();
            store.set_setting(CATALOG_KEY, &serde_json::to_string(&previous)?).await?;
            return Ok(false);
        }
        MarketReply::Rows(rows, tag) => (rows, tag),
    };

    let mut by_provider: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut splits: std::collections::BTreeMap<String, i32> = Default::default();
    for row in &rows {
        let model = row.get("model").and_then(|v| v.as_str()).unwrap_or_default();
        let vendor = row.get("provider").and_then(|v| v.as_str()).unwrap_or_default();
        let modality = row_modality(row);
        if model.is_empty() {
            continue;
        }
        if let Some(split) = row_split_pct(row) {
            splits.insert(model.to_string(), split);
        }
        // An image, video or speech row goes to the one family that has an
        // endpoint for it, and to nobody else — the vendor map is about *whose
        // model* it is, which is a different question from who can serve it.
        if let Some(allowed) = providers_for_modality(modality) {
            for p in allowed {
                by_provider.entry(p.as_str().to_string()).or_default().push(model.to_string());
            }
            continue;
        }
        // A custom endpoint is not tied to one of the built-in subscription
        // families, so keep every text model in its candidate pool — including
        // the ones whose catalog vendor maps to no provider at all, which are
        // otherwise filed under nothing and can never be sold. The endpoint's
        // own /models narrows this list before anything is advertised, so it
        // cannot widen an ordinary subscription lane.
        by_provider
            .entry(CUSTOM_PROVIDER.to_string())
            .or_default()
            .push(model.to_string());
        for p in providers_for_vendor(vendor) {
            by_provider.entry(p.as_str().to_string()).or_default().push(model.to_string());
        }
    }
    for list in by_provider.values_mut() {
        list.sort();
        list.dedup();
    }

    let changed = previous.by_provider != by_provider;
    // The prices ride along in the same record and are refreshed on their own,
    // much faster clock — so carry them over rather than blanking every band
    // verdict on the device every ten minutes.
    let fresh = SellableCatalog {
        fetched_at: now_secs(),
        by_provider,
        catalog_tag: tag,
        splits,
        ..previous
    };
    store.set_setting(CATALOG_KEY, &serde_json::to_string(&fresh)?).await?;
    if changed {
        // Every per-account listing was indexed against the old set, and one
        // that dropped a model the platform had not started trading yet is
        // wrong the moment this returns — not an hour later.
        store.set_setting(CATALOG_CHANGED_KEY, &fresh.fetched_at.to_string()).await?;
        tracing::info!("sellable catalog updated: {:?}", fresh.by_provider);
    }
    Ok(changed)
}

/// A catalog row's split price, when it has one worth showing.
///
/// Optional on purpose: the platform's own fallback rows carry no `split_pct`
/// at all, a model without a split carries `null`, and a server that predates
/// segments sends neither. All three mean "no split" and must read the same.
fn row_split_pct(row: &serde_json::Value) -> Option<i32> {
    let split = row.get("split_pct")?.as_i64()?;
    // Below 2 there is no price left under it for the open market to ask.
    (2..=100).contains(&split).then_some(split as i32)
}

/// The cached split price per model — see [`SellableCatalog::splits`].
pub async fn split_prices(store: &LocalStore) -> std::collections::BTreeMap<String, i32> {
    load_catalog(store).await.map(|c| c.splits).unwrap_or_default()
}

/// Pull what the market currently pays for every tradable model and cache it.
///
/// This is what the per-account price bands are judged against. It deliberately
/// does *not* fail the caller when the market is unreachable: a lane with no
/// known price keeps selling on the terms it already had (see
/// `pool::apply_price_band`), so an outage here costs freshness, not supply.
///
/// `/market/ratios` is the endpoint built for this — one Postgres query, no
/// Redis, safe to poll once a minute per device. A server that predates it
/// falls back to `/market/models`, which carries the same `ratio` field along
/// with the whole market board. The fallback matters more than it looks: the
/// client and the server ship separately, and without it every seller on an
/// older deployment reads no price at all — which is indistinguishable, on
/// screen, from a market that pays nothing.
pub async fn refresh_market_prices(store: &LocalStore, api_base: &str) -> anyhow::Result<()> {
    let _guard = MARKET_REFRESH.lock().await;
    let mut catalog = market_record(store, api_base).await?;
    if fresh_at(catalog.priced_at, PRICE_TTL) && !catalog.ratios.is_empty() {
        return Ok(());
    }
    let tag = catalog.price_tag.as_deref().filter(|_| !catalog.ratios.is_empty());
    let (rows, tag) = match fetch_market(api_base, "ratios", tag).await? {
        MarketReply::Unchanged => {
            catalog.priced_at = now_secs();
            return store.set_setting(CATALOG_KEY, &serde_json::to_string(&catalog)?).await;
        }
        MarketReply::Rows(rows, tag) => (rows, tag),
    };

    let mut ratios: std::collections::BTreeMap<String, i32> = Default::default();
    for row in rows {
        let model = row.get("model").and_then(|v| v.as_str()).unwrap_or_default();
        // `ratio` is the fraction of list price, in [0.10, 1.00]. A row without
        // one says nothing about the price and is skipped rather than defaulted
        // — a missing price and a price of zero are not the same claim.
        let Some(ratio) = row.get("ratio").and_then(serde_json::Value::as_f64) else {
            continue;
        };
        if model.is_empty() {
            continue;
        }
        ratios.insert(model.to_string(), (ratio * 100.0).round().clamp(0.0, 100.0) as i32);
    }
    if ratios.is_empty() {
        anyhow::bail!("the market returned no prices");
    }

    catalog.price_tag = tag;
    catalog.ratios = ratios;
    catalog.priced_at = now_secs();
    store.set_setting(CATALOG_KEY, &serde_json::to_string(&catalog)?).await?;
    Ok(())
}

/// Whether the cached catalog is due for a pull.
async fn catalog_is_stale(store: &LocalStore) -> bool {
    let fetched_at = load_catalog(store).await.map(|c| c.fetched_at).unwrap_or(0);
    !fresh_at(fetched_at, CATALOG_TTL)
}

/// Whether the cached market prices are due for a pull.
async fn prices_are_stale(store: &LocalStore) -> bool {
    let priced_at = load_catalog(store).await.map(|c| c.priced_at).unwrap_or(0);
    !fresh_at(priced_at, PRICE_TTL)
}

// ── Publisher policy (server-authoritative, mirrored locally) ──────────────

/// Local mirror of the server's `PublishConfig` (`GET/PUT /me/publish-config`).
///
/// The server owns this: it is applied there at every supply.declare and is
/// what a fresh install, a second device, or the operator sees. The mirror
/// exists so the client can render and pre-apply the policy while offline —
/// never as a second source of truth. Only `min_price` is applied locally
/// (as the declared floor); the reserve floor and the model lists are left to
/// the server, or they would be applied twice.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct PublishPolicy {
    #[serde(default)]
    pub reserve_floor: i64,
    #[serde(default)]
    pub max_rpm: i32,
    #[serde(default)]
    pub min_price: i64,
    #[serde(default)]
    pub model_whitelist: Vec<String>,
    #[serde(default)]
    pub model_blacklist: Vec<String>,
}

/// Settings key holding the mirrored policy JSON.
pub const POLICY_KEY: &str = "publish_policy";

/// The mirrored policy, or defaults when it has never been pulled.
pub async fn local_policy(store: &LocalStore) -> PublishPolicy {
    let raw = store.get_setting(POLICY_KEY).await.ok().flatten().unwrap_or_default();
    let mut policy: PublishPolicy = serde_json::from_str(&raw).unwrap_or_default();
    // Pre-mirror installs kept the price floor in its own setting; honour it
    // until the first pull replaces the whole policy.
    if policy.min_price == 0 {
        if let Ok(Some(legacy)) = store.get_setting("publish_price_min").await {
            policy.min_price = legacy.parse().unwrap_or(0);
        }
    }
    policy
}

/// Replace the mirrored policy.
pub async fn store_policy(store: &LocalStore, policy: &PublishPolicy) -> anyhow::Result<()> {
    store.set_setting(POLICY_KEY, &serde_json::to_string(policy)?).await?;
    Ok(())
}

fn antigravity_adapter() -> discovery::AntigravityAdapter {
    discovery::AntigravityAdapter(discovery::GeminiAdapter::new(
        crate::oauth::antigravity_client_id(), crate::oauth::antigravity_client_secret(),
    ))
}

/// Build the adapter for a provider using the resolved public client ids.
pub fn adapter_for(provider: &str) -> Option<Box<dyn ToolAdapter>> {
    match provider {
        p if asale_protocol::ids::is_claude_family(p) => Some(Box::new(discovery::ClaudeAdapter::new(
            Provider::from_str_opt(p)?,
            crate::oauth::claude_client_id(),
        ))),
        "codex" => Some(Box::new(discovery::CodexAdapter::new(crate::oauth::codex_client_id()))),
        "antigravity" => Some(Box::new(antigravity_adapter())),
        // Kimi Code / Grok CLI (device flow) and the two platform APIs (pasted
        // key, nothing to refresh). Both resolve from the provider id alone.
        other => {
            let p = Provider::from_str_opt(other)?;
            discovery::DeviceFlowAdapter::for_provider(p)
                .map(|a| Box::new(a) as Box<dyn ToolAdapter>)
                .or_else(|| {
                    discovery::ApiKeyAdapter::for_provider(p).map(|a| Box::new(a) as Box<dyn ToolAdapter>)
                })
        }
    }
}

// ── ConfigSource: register device → device_token for the WS handshake ───────

struct RestConfigSource {
    pool: Arc<StdMutex<AccountPool>>,
    server_api_base: String,
    gateway_ws_url: String,
    device_id: String,
    device_pubkey: String,
    /// For the re-bind proof (M1): registering this device under another
    /// asale user than the one it was last registered to is signed with the
    /// key that user's registration holds.
    identity: Arc<asale_client_core::DeviceIdentity>,
    store: Arc<LocalStore>,
}

/// The `rebind_sig` object for a `POST /devices` body (M1): this device key
/// signs `{device_id}|{ts}|{nonce}`. Always attached — the server only checks
/// it when the id already belongs to another asale user, and the client cannot
/// know that locally (an upgrade lands with no `device_owner` yet, so a
/// conditional proof would leave exactly the split-identity devices unable to
/// register). Signing is cheap; the key is the same one on the row when the
/// machine was reused, which is the case the server is protecting.
fn rebind_proof(identity: &asale_client_core::DeviceIdentity, device_id: &str) -> serde_json::Value {
    let ts = now_secs();
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let sig = identity.sign_b64(format!("{device_id}|{ts}|{nonce}").as_bytes());
    json!({"sig": sig, "ts": ts, "nonce": nonce})
}

/// Older clients recorded an identity challenge as an ordinary HTTP 400.
/// Import only evidence belonging to a current account on this installation,
/// before declaring supply. A manual resume must survive a reconnect.
async fn sync_verification_holds(
    store: &LocalStore, pool: &StdMutex<AccountPool>, checkpoint: &str,
    holds: Vec<(String, String, i64)>,
) -> anyhow::Result<()> {
    if store.get_setting(checkpoint).await?.is_some() { return Ok(()); }
    let tools = store.list_tools().await?;
    for (provider, fingerprint, at) in holds {
        if !asale_protocol::ids::is_claude_family(&provider) || fingerprint.is_empty() { continue; }
        let Some(tool) = tools.iter().find(|t| t.provider == provider
            && account_fingerprint(&provider, &t.account_id) == fingerprint) else { continue; };
        if store.import_verification_hold(&provider, &tool.account_id, at).await? {
            pool.lock().map_err(|_| anyhow::anyhow!("account pool unavailable"))?
                .restore_verification(&provider, &tool.account_id);
        }
    }
    store.set_setting(checkpoint, "1").await
}

#[async_trait]
impl ConfigSource for RestConfigSource {
    async fn ws_config(&self) -> anyhow::Result<WsConfig> {
        let mut access = keychain::get("access_token")?.ok_or_else(|| anyhow::anyhow!("not signed in"))?;
        let http = asale_client_core::http::plain();
        let owner = self.store.get_setting(crate::state::DEVICE_OWNER_SETTING).await?.unwrap_or_default();
        // Same 401-then-refresh-once shape as `commands::server_client::authed`.
        // Without it an access token that merely expired parks the reconnect
        // loop on a dead token: it never refreshes, so it retries the same
        // rejected credential until the app restarts.
        for attempt in 0..2 {
            let user = asale_client_core::cli_import::jwt_claims(&access)
                .and_then(|c| c["sub"].as_str().map(String::from))
                .unwrap_or_default();
            let checkpoint = format!("verification_sync_v1:{}:{user}", self.device_id);
            let sync = self.store.get_setting(&checkpoint).await?.is_none();
            let body = json!({
                "sync_verification_holds": sync,
                "device_id": self.device_id,
                "device_pubkey": self.device_pubkey,
                "client_name": crate::commands::client_name(&self.store).await?,
                "rebind_sig": rebind_proof(&self.identity, &self.device_id),
            });
            let resp = http
                .post(format!("{}/api/v1/devices", self.server_api_base))
                .header("authorization", format!("Bearer {access}"))
                .json(&body)
                .send()
                .await?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                access = crate::commands::server_client::refresh_access_token(&self.server_api_base, &http)
                    .await
                    .map_err(|e| anyhow::anyhow!("device registration failed: {e}"))?;
                continue;
            }
            let v: serde_json::Value = resp.json().await?;
            let device_token = v
                .get("device_token")
                .and_then(|t| t.as_str())
                .ok_or_else(|| anyhow::anyhow!("device registration failed: {v}"))?
                .to_string();
            if sync && v["verification_holds"].is_array() {
                let holds = serde_json::from_value(v["verification_holds"].clone())?;
                sync_verification_holds(&self.store, &self.pool, &checkpoint, holds).await?;
            }
            if !user.is_empty() && user != owner {
                let _ = self.store.record_device_owner(&self.device_id, &user).await;
            }
            return Ok(WsConfig {
                gateway_ws_url: self.gateway_ws_url.clone(),
                device_id: self.device_id.clone(),
                device_token,
            });
        }
        unreachable!("ws_config loop always returns")
    }
}

// ── SupplySource: the pool's lanes → supply items ───────────────────────────

/// Builds the declaration from the account pool, one entry per `(provider,
/// model)` lane.
///
/// The pool — not the `tools` table — is the source here because it is the only
/// place that knows the *runtime* half of a lane's state: what is cooling after
/// an upstream error, what the breaker has taken out, what a rate limit
/// suspended until when. `rebuild_pool` keeps its stored half (sell switches,
/// quota, daily caps) current, so reading one structure gives the whole
/// picture.
///
/// A lane that cannot serve is still declared, with `available: false` and the
/// reason. Dropping it instead would leave the seller staring at an empty
/// market board with no explanation, and the gateway with no way to tell
/// "withheld" from "this device fell over".
struct PoolSupplySource {
    store: Arc<LocalStore>,
    pool: Arc<StdMutex<AccountPool>>,
}

/// What all of one provider+model's accounts add up to.
#[derive(Default)]
struct LaneOffer {
    window_remaining: i64,
    concurrency_free: i32,
    /// Set only when nothing can serve the lane; the reason to show.
    pause: Option<(String, i64)>,
    /// Lowest floor among the accounts *serving* this lane, in whole percent of
    /// list price. `None` until one of them is actually selling.
    ///
    /// Only the serving accounts count. An account holding the lane back has an
    /// opinion about the price but no capacity behind it, and quoting a floor
    /// nothing can serve would let an idle account set the market's price.
    ask_ratio: Option<i64>,
    /// Marks for the credentials behind this lane, one per contributing
    /// account, collected in a set so the declaration does not change when the
    /// accounts happen to be iterated in a different order.
    credentials: std::collections::BTreeSet<String>,
    search_adapters: std::collections::BTreeSet<String>,
}

#[async_trait]
impl SupplySource for PoolSupplySource {
    async fn declare_items(&self) -> serde_json::Value {
        build_supply_items(&self.store, &self.pool).await
    }
}

/// The declaration this device would send right now, as a JSON array of
/// `SupplyItem`. Split out from the trait so it can be exercised directly.
pub async fn build_supply_items(store: &LocalStore, pool: &StdMutex<AccountPool>) -> serde_json::Value {
    build_supply(store, pool, None).await
}

struct LaneAccounts<'a> {
    provider: &'a str,
    model: &'a str,
    members: Vec<(String, String)>,
}

/// Read the same account cohort as a normal declaration for this lane. The
/// caller passes these local observations to the signed module.
pub(crate) async fn lane_account_observations(store: &LocalStore, pool: &StdMutex<AccountPool>, provider: &str, model: &str) -> serde_json::Value {
    let mut lane = LaneAccounts { provider, model, members: Vec::new() };
    build_supply(store, pool, Some(&mut lane)).await;
    let tools = store.list_tools().await.unwrap_or_default();
    let observations = lane.members.into_iter().filter_map(|(account_id, fingerprint)| {
        let tool = tools.iter().find(|tool| tool.provider == provider && tool.account_id == account_id)?.clone();
        Some(async move {
            let mut evidence = tokio::time::timeout(
                std::time::Duration::from_secs(8), vendor_account_observations(store, &tool),
            ).await.unwrap_or_default();
            evidence.extend([
                ("account_id".into(), json!(account_id)),
                ("fingerprint".into(), json!(fingerprint)),
            ]);
            serde_json::Value::Object(evidence)
        })
    });
    use futures_util::{stream, StreamExt};
    json!(stream::iter(observations.take(65)).buffered(8).collect::<Vec<_>>().await)
}

async fn vendor_account_observations(store: &LocalStore, tool: &asale_client_core::store::ToolRow) -> serde_json::Map<String, serde_json::Value> {
    use asale_client_core::http;
    use serde_json::{Map, Value};

    let (provider, account) = (tool.provider.as_str(), tool.account_id.as_str());
    let mut evidence = Map::new();
    if provider == "codex" {
        let header = crate::commands::usage::recent_codex_plan_header(store, account, now_secs()).await;
        evidence.insert("plan_header".into(), json!(header));
        evidence.insert("plan".into(), json!(resolve_plan(store, tool).await));
        return evidence;
    }

    if !asale_protocol::ids::is_claude_family(provider) && !matches!(provider, "antigravity" | "gemini") {
        return evidence;
    }
    if !crate::claude_refresh::may_poll(store, tool, now_secs()).await {
        return evidence;
    }
    let Ok(Some(token)) = keychain::get(&keychain::token_ref(provider, account)) else { return evidence };
    if asale_protocol::ids::is_claude_family(provider) {
        let client = http::for_subscription(&tool.sell_proxy);
        if let Ok(profile) = asale_client_core::discovery::fetch_claude_profile(&client, &token).await {
            evidence.insert("live_tier".into(), json!(profile.pointer("/organization/rate_limit_tier").and_then(Value::as_str)));
            evidence.insert("live_organization".into(), json!(profile.pointer("/organization/organization_type").and_then(Value::as_str)));
            let email = profile.pointer("/account/email").or_else(|| profile.pointer("/account/email_address"));
            evidence.insert("live_email".into(), json!(email.and_then(Value::as_str)));
        }
    } else {
        let profile = if provider == "antigravity" {
            match antigravity_quota_route(store, account).await {
                Some((project, proxy)) => asale_client_core::antigravity::account_profile(
                    &http::for_antigravity(&proxy), &token, &project,
                ).await.ok(),
                None => None,
            }
        } else {
            crate::commands::usage::gemini_account_profile(&http::for_subscription(&tool.sell_proxy), &token).await.ok()
        };
        if let Some(profile) = profile {
            // Only the tier identifiers and labels enter the module.
            for (field, alias) in [("paidTier", "paid_tier"), ("currentTier", "current_tier")] {
                if let Some(tier) = [field, alias].into_iter().find_map(|key| profile.get(key).filter(|tier| tier.is_object())) {
                    let id = tier["id"].as_str().filter(|id| !id.trim().is_empty());
                    let name = tier["name"].as_str().filter(|name| !name.trim().is_empty());
                    if id.is_some() || name.is_some() {
                        evidence.insert(field.into(), json!({ "id": id, "name": name }));
                    }
                }
            }
        }
    }
    evidence
}

async fn build_supply(store: &LocalStore, pool: &StdMutex<AccountPool>, mut inspected: Option<&mut LaneAccounts<'_>>) -> serde_json::Value {
    let price_min: i64 = local_policy(store).await.min_price;
    let now = now_secs();
    // The dialect each lane is offered in, decided once and used both to pick
    // whose capacity counts towards it below and to pick who serves it when the
    // work arrives (`PoolTokens::acquire`). Empty for every provider whose
    // upstream is the vendor's, which settles the dialect on its own.
    let (views, lane_wires) = match pool.lock() {
        Ok(p) => {
            let views = p.lane_views(now);
            let mut wires: std::collections::BTreeMap<(String, String), Wire> = Default::default();
            for v in views.iter().filter(|v| v.upstream_wire.is_some()) {
                let k = (v.provider.clone(), v.model.clone());
                if let std::collections::btree_map::Entry::Vacant(e) = wires.entry(k) {
                    if let Some(w) = p.lane_wire(&v.provider, &v.model, now) {
                        e.insert(w);
                    }
                }
            }
            (views, wires)
        }
        Err(_) => return json!([]),
    };

    let mut offers: std::collections::BTreeMap<(String, String), LaneOffer> = Default::default();
    let mut wire_conflicts = 0usize;
    for v in views {
        if !asale_protocol::PROVIDERS.iter().any(|p|p.id==v.provider&&p.offered_by_default){continue;}
        // An account the operator has not switched on for selling is not on
        // the market at all — not even as a paused lane.
        if !v.sell_enabled {
            continue;
        }
        // A Claude subscription is only served dressed as Claude Code, and
        // that fingerprint is a separately signed module (`cloak`). Until one
        // is loaded the executor refuses such tasks, so offering the lane
        // would only collect refusals — leave it off the market instead.
        if asale_protocol::ids::is_claude_family(&v.provider)
            && v.upstream_base.is_none()
            && !asale_client_core::cloak::available()
        {
            continue;
        }
        let key = (v.provider.clone(), v.model.clone());
        // A lane carries one dialect. An endpoint of this device that serves
        // the same model in another one is left out rather than added in: its
        // capacity would be declared under a dialect it cannot answer, and the
        // gateway would build a body it can only refuse. It stays sellable for
        // every model the winning dialect does not already cover.
        if let (Some(w), Some(own)) = (lane_wires.get(&key), v.upstream_wire) {
            if own != *w {
                wire_conflicts += 1;
                continue;
            }
        }
        let offer = offers.entry(key).or_default();
        if let Some(provider) = Provider::from_str_opt(&v.provider) {
            offer.search_adapters.insert(asale_protocol::search::adapter(provider, v.upstream_base.as_deref().unwrap_or(""), &v.model).to_string());
        }
        let mark = credential_mark(&v.provider, &v.account_id, &v.upstream_base);
        if let Some(lane) = inspected.as_deref_mut() {
            if lane.provider == v.provider && lane.model == v.model {
                lane.members.push((v.account_id.clone(), mark.clone()));
            }
        }
        offer.credentials.insert(mark);
        if v.status == "selling" {
            // Each account's headroom is its own (spec §4): summing here never
            // lets one account borrow another's, because `rebuild_pool`
            // computed each figure from that account's own daily cap.
            //
            // An account the operator has not capped declares the same flat,
            // large window a metered key does: there is no local number that
            // says how much of a subscription is left, and inventing one is
            // exactly what used to take live lanes off the market.
            offer.window_remaining = offer.window_remaining.saturating_add(match v.quota_remaining {
                asale_client_core::pool::UNCAPPED => CUSTOM_WINDOW_TOKENS as i64,
                q => q.min(i64::MAX as u64) as i64,
            });
            // The cheapest of them is what this device is asking: a buyer that
            // meets it gets served by that account, whatever the others want.
            offer.ask_ratio = Some(offer.ask_ratio.map_or(v.min_ratio, |a| a.min(v.min_ratio)));
            // The seller's own ceiling, not a constant: the gateway declines to
            // send an account more than this many tasks at once, which is what
            // makes the setting binding rather than advisory — enforcing it only
            // here would mean refusing work already routed to us, and the market
            // charges that to the lane's reputation.
            offer.concurrency_free += v.concurrency_max as i32;
        } else {
            let reason = v.paused_reason.clone().unwrap_or_else(|| match v.status.as_str() {
                "cooldown" => "cooldown".into(),
                "expired" => "auth".into(),
                other => other.into(), // exhausted → quota, below
            });
            let reason = if reason == "exhausted" { "quota".into() } else { reason };
            let resume_at = v.resume_at.max(v.cooldown_until.unwrap_or(0));
            // Prefer the reason that comes back soonest, so a lane with one
            // broken account and one merely cooling reads as "back in 30s"
            // rather than "needs attention".
            let better = match &offer.pause {
                None => true,
                Some((_, prev)) => soonest(resume_at, *prev),
            };
            if better {
                offer.pause = Some((reason, resume_at));
            }
        }
    }

    // Built as the shared `SupplyItem`, not as a hand-spelled `json!` object:
    // this is the frame the gateway deserializes into that very struct, so the
    // field names are the server's to choose and ours to compile against.
    let items: Vec<SupplyItem> = offers
        .into_iter()
        .filter_map(|((provider, model), o)| {
            // A provider this build does not know is not declarable — the
            // gateway would reject the whole frame on the unknown variant.
            let wire = lane_wires.get(&(provider.clone(), model.clone())).copied();
            let provider = Provider::from_str_opt(&provider)?;
            let mut item = SupplyItem::offered(
                &model,
                provider,
                o.window_remaining,
                price_min,
                "",
                o.concurrency_free,
            );
            // Declared only where it is the lane's own answer; leaving it empty
            // for everyone else is what keeps the gateway building a
            // subscription's body from the vendor it belongs to.
            if let Some(w) = wire {
                item = item.speaking(w);
            }
            // Declared whenever an account is serving this lane, so the market
            // can price an idle minute at the best ask instead of at its floor.
            if let Some(ask) = o.ask_ratio {
                item = item.asking(ask as i32);
            }
            item.credential_fp = asale_protocol::frame::lane_credential_fp(&o.credentials);
            // A mixed lane can lease any contributing account, so only report
            // native search when every account agrees on its owner.
            if o.search_adapters.len() == 1 {
                item.search_adapter = o.search_adapters.iter().next().cloned().unwrap_or_default();
            }
            Some(if o.window_remaining > 0 {
                item
            } else {
                let (reason, resume_at) = o.pause.unwrap_or_else(|| ("quota".to_string(), 0));
                item.paused(&reason, resume_at)
            })
        })
        .collect();
    if wire_conflicts > 0 {
        tracing::warn!(
            "{wire_conflicts} lane(s) left out: another endpoint on this device already offers \
             those models in a different protocol, and a lane can only be sold in one"
        );
    }
    json!(items)
}

/// A stable, opaque mark for one account's credential.
///
/// # What goes in
///
/// What identifies *which subscription* is behind the lane, and nothing else:
/// the provider, the account key, and — for the one provider whose host is the
/// operator's own — where its requests go. Repointing a custom endpoint at a
/// different upstream is exactly the change this exists to notice, and it is
/// invisible in the account id alone.
///
/// Not the token. The token rotates on its own schedule — refreshed hourly on
/// some providers — and a mark that moved with it would demand a fresh
/// verification every hour for no reason at all.
///
/// # Why it is salted
///
/// The mark leaves this machine, so an unsalted hash of an email address is an
/// email address: the set of possible inputs is small enough to enumerate, and
/// the same seller on two devices would hash identically, making the two
/// linkable by anyone who saw both. The salt is per install and never leaves,
/// which keeps the value stable where it needs to be — this lane, this device,
/// over time — and meaningless anywhere else.
fn credential_mark(provider: &str, account_id: &str, upstream_base: &Option<String>) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(credential_salt().as_bytes());
    h.update(b"|");
    h.update(provider.as_bytes());
    h.update(b"|");
    h.update(account_id.as_bytes());
    h.update(b"|");
    h.update(upstream_base.as_deref().unwrap_or("").as_bytes());
    hex16(&h.finalize())
}

/// The identity shared by test routing and transaction attribution.
pub(crate) fn account_fingerprint(provider: &str, account_id: &str) -> String {
    credential_mark(provider, account_id, &None)
}

fn hex16(bytes: &[u8]) -> String {
    bytes.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Per-install salt for [`credential_mark`], generated once and kept locally.
///
/// Read through a `OnceLock` because it is consulted for every account on
/// every declaration — once a minute, forever — and the file behind it never
/// changes.
fn credential_salt() -> &'static str {
    static SALT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SALT.get_or_init(|| {
        let path = std::path::PathBuf::from(crate::state::data_dir()).join("credential-salt");
        if let Ok(s) = std::fs::read_to_string(&path) {
            let s = s.trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
        let fresh = uuid::Uuid::new_v4().simple().to_string();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // A failed write is survivable and must not be fatal: the salt is
        // regenerated next start, every mark changes, and the platform asks
        // for one extra verification per lane. Refusing to publish over it
        // would be the worse trade.
        if let Err(e) = std::fs::write(&path, &fresh) {
            tracing::warn!("could not persist the credential salt ({e}); lanes will re-verify once");
        }
        fresh
    })
}

/// Whether `a` is a nearer (and known) return time than `b`. 0 means "needs the
/// operator", which is the furthest away there is.
fn soonest(a: i64, b: i64) -> bool {
    match (a, b) {
        (0, _) => false,
        (_, 0) => true,
        (a, b) => a < b,
    }
}

/// Resolve the plan label for a tool row: prefer the settings entry written at
/// OAuth/import time, fall back to the tools column.
async fn resolve_plan(store: &LocalStore, tool: &asale_client_core::store::ToolRow) -> Option<String> {
    if let Ok(Some(p)) = store.get_setting(&format!("plan:{}:{}", tool.provider, tool.account_id)).await {
        if !p.is_empty() {
            return Some(p);
        }
    }
    tool.plan.clone()
}

// ── TokenProvider: pool-selected account, secret-store lookup at injection ──

/// A lane state change worth acting on outside the executor's hot path.
///
/// `report` runs on the task's thread holding the pool lock, so it must not
/// touch SQLite or the socket. It posts one of these instead; `spawn_lane_loop`
/// does the slow half — persist the pause, then re-declare supply so the
/// gateway stops sending work this device has just decided it cannot do.
#[derive(Debug, Clone)]
pub struct LaneEvent {
    pub provider: String,
    pub account_id: String,
    pub model: String,
    /// None = the lane merely changed (cooldown, quota decay): re-declare only.
    pub paused: Option<String>,
    pub last_error: String,
}

pub type LaneSender = tokio::sync::mpsc::UnboundedSender<LaneEvent>;

/// Pool-backed token provider (spec §4). `acquire` picks an account whose lane
/// for the requested model is serving, reads its token from the encrypted
/// secret store at injection time, and `report` feeds the outcome back into the
/// lane's recovery ladder (§4.5).
pub struct PoolTokens {
    pub pool: Arc<StdMutex<AccountPool>>,
    pub lanes: Option<LaneSender>,
    pub store: Option<Arc<LocalStore>>,
}

impl PoolTokens {
    fn emit(&self, provider: &str, account_id: &str, model: &str, paused: Option<PauseReason>, last_error: &str) {
        let Some(tx) = &self.lanes else { return };
        let _ = tx.send(LaneEvent {
            provider: provider.to_string(),
            account_id: account_id.to_string(),
            model: model.to_string(),
            paused: paused.map(|r| r.as_str().to_string()),
            last_error: last_error.to_string(),
        });
    }
}

#[async_trait]
impl TokenProvider for PoolTokens {
    fn login_replaced(&self, provider: &str, lease: &LeasedToken) -> bool {
        asale_protocol::ids::is_claude_family(provider)
            && keychain::get(&keychain::token_ref(provider, &lease.account_id))
                .is_ok_and(|current| current.is_some_and(|token| token != lease.token))
    }

    async fn hold_disabled_login(&self, provider: &str, lease: &LeasedToken) {
        if let Some(store) = &self.store {
            if let Err(error) = crate::claude_refresh::hold_rejected_login(store, provider, &lease.account_id, &lease.token).await {
                tracing::warn!(provider, %error, "could not persist Claude account restriction");
            }
        }
    }

    fn acquire_recovery(&self, provider: &str, model: &str) -> Option<LeasedToken> {
        let (picked, recovery) = self.pool.lock().ok()?.pick_for_recovery(provider, model, now_secs())?;
        let Some(token) = keychain::get(&picked.keychain_ref).ok().flatten() else {
            if let Ok(mut pool) = self.pool.lock() {
                pool.release_recovery(provider, &picked.account_id, 0);
            }
            return None;
        };
        Some(LeasedToken {
            token,
            account_id: picked.account_id,
            upstream_account_id: picked.upstream_account_id,
            upstream_base: picked.upstream_base,
            upstream_wire: picked.upstream_wire,
            upstream_model: picked.upstream_model,
            sell_proxy: Some(picked.sell_proxy),
            antigravity_project: picked.antigravity_project,
            recovery: Some(recovery),
            ..Default::default()
        })
    }

    fn release_recovery(&self, provider: &str, lease: &LeasedToken, tokens_used: u64) {
        if let Ok(mut pool) = self.pool.lock() {
            pool.release_recovery(provider, &lease.account_id, tokens_used);
        }
        self.emit(provider, &lease.account_id, "", None, "");
    }

    async fn recover(&self, provider: &str, model: &str, lease: &LeasedToken) {
        let Some(checked) = &lease.recovery else { return; };
        if keychain::get(checked.keychain_ref()).ok().flatten().as_deref() != Some(lease.token.as_str()) {
            return;
        }
        if !self.pool.lock().is_ok_and(|mut pool| pool.finish_recovery(provider, &lease.account_id, model, checked, now_secs())) {
            return;
        }
        if let (Some(store), Some(reason)) = (&self.store, checked.pause_reason()) {
            if let Err(error) = store.clear_lane_pause_if_reason(provider, &lease.account_id, model, reason.as_str()).await {
                tracing::warn!(provider, model, %error, "could not persist recovered lane");
            }
        }
    }

    // `token_for` keeps the trait default (`None`): no lane is ever leased for
    // an empty model, so the old override could only ever answer `None` too.

    fn session_for(&self, account_id: &str) -> Option<String> {
        crate::session::claude_session_for(account_id)
    }

    fn has_alternate(&self, provider: &str, model: &str, except: &str) -> bool {
        self.pool.lock().is_ok_and(|pool| pool.alternate_available(provider, model, except, now_secs()))
    }

    fn acquire(&self, provider: &str, model: &str) -> Option<LeasedToken> {
        self.acquire_priced(provider, model, None)
    }

    fn acquire_priced(&self, provider: &str, model: &str, price: Option<&asale_protocol::payload::SalePrice>) -> Option<LeasedToken> {
        // Sale traffic may only ever be served by an account the user switched
        // on for selling, on a lane that is not cooling or paused —
        // `pick_for_sale`, not `pick`.
        //
        // And, for a provider whose accounts each hold their own endpoint, only
        // by one speaking the dialect this lane was declared in: the body in
        // hand was built for that dialect, and the same rule chose it here as
        // chose it in the declaration.
        let picked = {
            let mut pool = self.pool.lock().ok()?;
            let now = now_secs();
            let wire = pool.lane_wire(provider, model, now);
            match price {
                Some(price) => pool.pick_at_sale_price(provider, model, wire, now, price)?,
                None => pool.pick_for_sale(provider, model, wire, now)?,
            }
        };
        match keychain::get(&picked.keychain_ref).ok().flatten() {
            Some(token) => Some(LeasedToken {
                token,
                account_fingerprint: account_fingerprint(provider, &picked.account_id),
                account_id: picked.account_id,
                session_id: None,
                upstream_account_id: picked.upstream_account_id,
                upstream_base: picked.upstream_base,
                upstream_wire: picked.upstream_wire,
                upstream_model: picked.upstream_model,
                sell_proxy: Some(picked.sell_proxy),
                antigravity_project: picked.antigravity_project,
                recovery: None,
            }),
            None => {
                // Keychain entry vanished — release the lease and flag the account.
                let paused = self.pool.lock().ok().and_then(|mut pool| {
                    pool.on_error(provider, &picked.account_id, model, UpstreamErrorKind::AuthFailed, "missing credential", now_secs())
                });
                self.emit(provider, &picked.account_id, model, paused, "missing credential");
                None
            }
        }
    }

    fn saturated(&self, provider: &str, model: &str) -> bool {
        let Ok(pool) = self.pool.lock() else { return false };
        let now = now_secs();
        let wire = pool.lane_wire(provider, model, now);
        pool.lane_saturated(provider, model, wire, now)
    }

    fn report(&self, provider: &str, account_id: &str, model: &str, outcome: TaskOutcome) {
        if account_id.is_empty() {
            return;
        }
        let now = now_secs();
        // Which lanes the outcome actually moved. Almost always just the one
        // that failed — but an auth failure is the *account's*, and `on_error`
        // pauses every lane it has. Emitting only the failing model left the
        // other lanes' pauses in memory alone: `spawn_lane_loop` never saw them,
        // so nothing was written to disk, and the next daemon start put five of
        // this account's six lanes straight back on the market to earn the same
        // 401 — and a fresh reputation hit — one buyer at a time.
        let mut touched: Vec<String> = Vec::new();
        let (paused, detail) = {
            let Ok(mut pool) = self.pool.lock() else { return };
            let out = match outcome {
                TaskOutcome::Success { tokens_used } => {
                    pool.on_success(provider, account_id, model, tokens_used);
                    (None, String::new())
                }
                TaskOutcome::RateLimited { reset_at } => {
                    let d = "upstream rate limit (429)";
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::RateLimited { reset_at }, d, now), d.to_string())
                }
                TaskOutcome::ModelCapacity { reset_at } => {
                    let d = "Antigravity: upstream model capacity exhausted";
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::ModelCapacity { reset_at }, d, now), d.to_string())
                }
                TaskOutcome::ServerError => {
                    let d = "upstream error (5xx/transport)";
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::ServerError, d, now), d.to_string())
                }
                // C4: handed to another local account — slot back, lane aside
                // for a moment, no streak charged and nothing to persist.
                TaskOutcome::HandedOff => {
                    pool.on_handoff(provider, account_id, model, now);
                    (None, String::new())
                }
                TaskOutcome::AuthFailed | TaskOutcome::AccountDisabled => {
                    let d = if matches!(outcome, TaskOutcome::AccountDisabled) {
                        "account_disabled"
                    } else {
                        "authentication failed (401/403)"
                    };
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::AuthFailed, d, now), d.to_string())
                }
                TaskOutcome::ProxyFailed => {
                    let d = "SOCKS proxy connection failed";
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::ProxyFailed, d, now), d.to_string())
                }
                TaskOutcome::ClientUnsupported => {
                    let d = "UNSUPPORTED_CLIENT: upstream no longer supports this OAuth client; migrate the account";
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::ClientUnsupported, d, now), d.to_string())
                }
                TaskOutcome::Unsupported => {
                    let d = "upstream does not serve this model";
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::Unsupported, d, now), d.to_string())
                }
                TaskOutcome::CreditsRequired => {
                    let d = "this model needs usage credits — enable extra usage at claude.ai/settings/usage";
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::CreditsRequired, d, now), d.to_string())
                }
                // The pool treats it as the rate limit it is; the operator is
                // told what it actually is, because waiting this one out does
                // nothing — the allowance only comes back if they top it up.
                // Which top-up depends on whose allowance ran out: a Claude
                // subscription has one page, a resold API key has whatever its
                // vendor's is, and naming Anthropic's to the operator of an
                // empty OpenRouter key sends them to the wrong wallet.
                TaskOutcome::QuotaExhausted { reset_at } => {
                    let d = if asale_protocol::ids::is_claude_family(provider) {
                        "extra usage exhausted — top up at claude.ai/settings/usage"
                    } else {
                        "upstream credit exhausted — top up this account with its provider"
                    };
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::RateLimited { reset_at }, d, now), d.to_string())
                }
                // Not the account's quota and not reported to the pool as one:
                // `RateLimited` cools the whole account, and this refusal says
                // nothing about the plan window the other models sell from.
                // The seller is told which bill it landed on, because "rate
                // limited" beside a window at 40% is a message nobody can act on.
                TaskOutcome::ThirdPartyWall => {
                    let d = "Anthropic billed this request as a third-party app (extra usage, not the plan) — \
                             plan window unaffected; this model retries shortly, other models keep selling";
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::ThirdPartyWall, d, now), d.to_string())
                }
                TaskOutcome::VerificationRequired => {
                    let d = if provider == "antigravity" {
                        asale_client_core::antigravity::VERIFICATION_DIAGNOSTIC
                    } else {
                        asale_protocol::upstream_error::VERIFICATION_REQUIRED
                    };
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::VerificationRequired, d, now), d.to_string())
                }
                TaskOutcome::AntigravityTosViolation => {
                    let d = asale_client_core::antigravity::TOS_DIAGNOSTIC;
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::AntigravityTosViolation, d, now), d.to_string())
                }
                TaskOutcome::Blocked => {
                    let d = "upstream refused the request (403)";
                    (pool.on_error(provider, account_id, model, UpstreamErrorKind::Blocked, d, now), d.to_string())
                }
            };
            // Publish exactly the transitions the pool accepted. In particular,
            // a manual pause set while a request was in flight must survive.
            if matches!(out.0, Some(PauseReason::Auth | PauseReason::ClientUnsupported)) {
                let reason = out.0.map(|r| r.as_str());
                touched.extend(pool.lane_views(now).into_iter()
                    .filter(|v| v.provider == provider && v.account_id == account_id
                        && v.paused_reason.as_deref() == reason)
                    .map(|v| v.model));
            } else {
                touched.push(model.to_string());
            }
            out
        };
        for m in touched {
            self.emit(provider, account_id, &m, paused, &detail);
        }
    }
}

/// Receives `control` frames the gateway sends when *its* backstop takes one of
/// this device's lanes out (spec §4.5). The client usually gets there first;
/// this is what keeps the two views from diverging when it does not.
pub struct GatewayLaneControl {
    pub pool: Arc<StdMutex<AccountPool>>,
    pub lanes: Option<LaneSender>,
    /// Woken when the server says a certification challenge is waiting.
    pub certification_wakeup: Option<Arc<tokio::sync::Notify>>,
}

impl asale_client_core::LaneControl for GatewayLaneControl {
    fn on_certification_challenge(&self) {
        if let Some(n) = &self.certification_wakeup {
            n.notify_one();
        }
    }

    fn on_lane_pause(&self, model: &str, reason: &str, requires_user: bool, lane: &str, account_fingerprint: &str) {
        if model.is_empty() {
            return;
        }
        // An upstream failure with no attribution must never fan out. Only
        // catalog retirement is a legitimate model-wide control message.
        let provider = lane.rsplit_once('|').map(|(_, p)| p).filter(|p| !p.is_empty());
        let cause = PauseReason::parse(reason)
            .unwrap_or(if requires_user { PauseReason::Breaker } else { PauseReason::RateLimit });
        if matches!(cause, PauseReason::TosViolation | PauseReason::VerificationRequired | PauseReason::ProxyError)
            || (cause != PauseReason::Untradable && (provider.is_none() || account_fingerprint.is_empty())) {
            return;
        }
        let mut touched: Vec<(String, String)> = Vec::new();
        if let Ok(mut pool) = self.pool.lock() {
            for v in pool.lane_views(now_secs()) {
                if v.model == model && v.sell_enabled
                    && (account_fingerprint.is_empty() || account_fingerprint == crate::publisher::account_fingerprint(&v.provider, &v.account_id))
                    && !v.requires_user
                    && provider.is_none_or(|p| v.provider == p) {
                    touched.push((v.provider, v.account_id));
                }
            }
            for (provider, account_id) in &touched {
                pool.pause_lane(provider, account_id, model, cause, 0);
            }
        }
        for (provider, account_id) in touched {
            if let Some(tx) = &self.lanes {
                let _ = tx.send(LaneEvent {
                    provider,
                    account_id,
                    model: model.to_string(),
                    paused: Some(cause.as_str().to_string()),
                    last_error: format!("gateway account: {reason}"),
                });
            }
        }
    }
}

/// Rebuild the pool's account set from the store (called at startup, after any
/// account change, and periodically so quota estimates stay fresh). Preserves
/// live cooldown state for accounts that persist.
pub async fn rebuild_pool(store: &LocalStore, pool: &StdMutex<AccountPool>) {
    let tools = match store.list_tools().await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("pool rebuild: list_tools failed: {e}");
            return;
        }
    };
    let catalog = load_catalog(store).await;
    // An account synced out of a local CLI's own directory stops being this
    // device's to sell while that CLI is buying through the market. Dropped from
    // the pool rather than merely switched off, because the pool is also what
    // `list_accounts` renders: the sell page must not show an account it is not
    // offering. asale's own logins (`origin = oauth`) and pasted keys are
    // unaffected — they are not the local CLI's credential.
    let buying = crate::tool_config::buying_set(
        store,
        tools.iter().filter(|t| t.origin.as_deref() == Some("import")).map(|t| t.provider.as_str()),
    )
    .await;
    let mut fresh = Vec::new();
    // Only the vendor-stated reset instants: a spent model window is what makes
    // the vendor ask for credits, so its rollover ends a `Credits` pause too.
    let mut scope_resets: std::collections::HashMap<(String, String, String), i64> =
        std::collections::HashMap::new();
    for tool in &tools {
        if !asale_protocol::PROVIDERS.iter().any(|p|p.id==tool.provider&&p.offered_by_default){continue;}
        if tool.origin.as_deref() == Some("import") && buying.contains(&tool.provider) {
            continue;
        }
        let plan = resolve_plan(store, tool).await;
        let expires_at: Option<i64> = store
            .get_setting(&exp_key(&tool.provider, &tool.account_id))
            .await
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok());
        let used_today = store
            .served_tokens_today_for_account(&tool.provider, &tool.account_id)
            .await
            .unwrap_or(0);
        // What the provider itself says about this account's windows, if a
        // recent reading is banked. Read for two things only: the *model-scoped*
        // windows below (a weekly Opus cap the vendor names, which takes that
        // one lane off and leaves the rest selling), and the Sell page's
        // utilisation bar.
        //
        // Deliberately *not* turned into a token headroom any more. It used to
        // be — `plan_cap × headroom − sales since the reading` — and a guessed
        // cap an order of magnitude too small meant four minutes of real agent
        // traffic zeroed it, pulled every lane of the account off the market,
        // and left the only seller of a model unbuyable until the next five
        // minute poll put it back. The subscription's real limit is the
        // subscription's to state. See `AccountPool::on_error` for rate limits.
        let gate = crate::commands::usage::account_quota_gate(store, &tool.provider, &tool.account_id, now_secs()).await;
        // Two ways an account stops, and neither is an estimate:
        //
        //   * the vendor's own reading says an account-wide window is *fully*
        //     spent — its verdict, in its own units, with the instant it comes
        //     back. Selling into that only burns buyer requests and this
        //     device's reputation on 429s we were told about in advance;
        //   * the operator's own daily cap, which they typed in.
        //
        // Everything in between — "77% of a guessed 4.4M, minus what we sold
        // since the reading" — is gone.
        let vendor_spent = gate.as_ref().is_some_and(|(g, _)| g.exhausted());
        let quota = match (vendor_spent, tool.sell_daily_limit) {
            (true, _) => 0,
            (_, lim) if lim > 0 => (lim as u64).saturating_sub(used_today),
            _ => asale_client_core::pool::UNCAPPED,
        };
        // Codex is the one family whose upstream serves a narrower set than the
        // catalog lists, and the set belongs to the account rather than to the
        // provider — so it is resolved per account, here.
        // The endpoint's own `/models`, indexed by market id. Only a custom
        // account has one; the aliases ride onto the account below so the
        // executor can put the endpoint's own spelling back into the body.
        let mut antigravity_project = None;
        let listing = match tool.provider.as_str() {
            "antigravity" => {
                let (listing, project) = antigravity_listing(store, tool).await;
                antigravity_project = project;
                Some(listing)
            }
            CUSTOM_PROVIDER => Some(custom_endpoint_models(store, tool).await),
            // Alibaba serves a different set from the one OpenRouter prices
            // under `qwen/*`, so its own `/models` decides — see
            // `vendor_endpoint_models` for what goes wrong without this.
            "kimi_api" => Some(vendor_endpoint_models(store, tool, Provider::KimiApi).await),
            p if p == Provider::Qwen.as_str() => {
                Some(vendor_endpoint_models(store, tool, Provider::Qwen).await)
            }
            // Every id an aggregator key can serve is `vendor/model`, and the
            // market trades the bare half — so without its own `/models` there
            // is no alias table, and every request would go upstream under a
            // name OpenRouter has never heard of.
            p if p == Provider::Openrouter.as_str() => {
                Some(vendor_endpoint_models(store, tool, Provider::Openrouter).await)
            }
            _ => None,
        };
        // An OpenAI-schema endpoint with no `/responses` route cannot serve the
        // responses-only models at all: every request that carries a tool comes
        // back 400, which costs a buyer a turn and this device its reputation
        // for a lane that could never have worked. With the route,
        // `AccountRuntime::wire_for` offers them there instead. Read after the
        // listing, which is what probes and records the answer.
        let lite_unsellable = tool.provider == CUSTOM_PROVIDER
            && custom_wire(store, &tool.account_id).await == Wire::Openai
            && !custom_has_responses(store, &tool.account_id).await;
        let entitled = match tool.provider.as_str() {
            "codex" => Some(codex_entitlement(store, tool).await),
            "kimi_api" => Some(listing.as_ref().map(|l| l.market_ids()).unwrap_or_default()),
            // Same contract as Codex's entitlement: an empty answer means
            // advertise nothing, because a model the endpoint will refuse costs a
            // consumer a failed turn and this device its reputation.
            p if Provider::from_str_opt(p).is_some_and(asale_protocol::providers::resells_other_vendors) => Some(offerable(
                listing.as_ref().map(|l| l.market_ids()).unwrap_or_default(),
                lite_unsellable,
            )),
            _ => None,
        };
        let mut a = AccountRuntime::new(&tool.provider, &tool.account_id, &tool.keychain_ref)
            .with_models(sellable_models(&catalog, &tool.provider, entitled.as_deref()));
        a.account_fingerprint = account_fingerprint(&tool.provider, &tool.account_id);
        a.antigravity_project = antigravity_project;
        a.upstream_account_id = store
            .get_setting(&upstream_acct_key(&tool.provider, &tool.account_id))
            .await
            .ok()
            .flatten()
            .filter(|s| !s.is_empty());
        a.plan = plan;
        a.quota_remaining = quota;
        // Keep waiting until the last exhausted account window resets.
        a.quota_reset_at = match (quota == 0, vendor_spent) {
            (false, _) => None,
            (true, true) => gate.as_ref().and_then(|(g, _)| g.account_resume_at(0)).filter(|t| *t > 0),
            (true, false) => Some(crate::commands::day_start_ts() + 86_400),
        };
        // Reuse the pool's expired status to prevent dispatch and show the
        // existing reconnect prompt, even before the old access token expires.
        a.expires_at = if crate::claude_refresh::blocked(store, tool).await.unwrap_or(true) {
            Some(0)
        } else {
            expires_at
        };
        a.sell_enabled = tool.provider != "gemini" && tool.sell_enabled;
        a.sell_proxy = tool.sell_proxy.clone();
        a.origin = tool.origin.clone();
        a.used_today = used_today;
        a.sell_daily_limit = tool.sell_daily_limit;
        if !crate::commands::accounts::is_key_credential(&tool.provider, &tool.account_id, tool.origin.as_deref()) {
            a.sell_window_limit = tool.sell_window_limit;
        }
        a.sell_models = tool.sell_models.clone();
        a.sell_min_ratio = tool.sell_min_ratio;
        a.sell_max_ratio = tool.sell_max_ratio;
        a.concurrency_max = tool.sell_concurrency as u32;
        // Only a custom account has one, and without it the executor would send
        // its traffic to the gateway's placeholder host — which is exactly the
        // failure the placeholder is chosen to make loud.
        a.upstream_base = store
            .get_setting(&custom_base_key(&tool.account_id))
            .await
            .ok()
            .flatten()
            .filter(|s| !s.is_empty());
        // Read for a custom account only: it is what turns that base into a
        // full URL and decides the header its key is sent in.
        a.upstream_wire = match a.upstream_base.is_some() {
            true => Some(custom_wire(store, &tool.account_id).await),
            false => None,
        };
        // Same read, same reason: it is what lets one endpoint offer the
        // responses-only models on the route that can serve them.
        a.upstream_responses = custom_has_responses(store, &tool.account_id).await;
        // Empty for every other provider: their model ids are the market's
        // already, so there is nothing to translate on the way out.
        a.model_aliases = listing.map(|l| l.aliases).unwrap_or_default();
        if let Some((gate, at)) = &gate {
            a.apply_quota_gate(Some(gate), at + crate::commands::usage::GATE_SNAPSHOT_MAX_AGE);
            // Only an exhausted upstream window can explain a Credits pause.
            for model in a.lanes.keys() {
                let upstream = a.model_aliases.get(model).unwrap_or(model);
                let reset = gate.model_windows.iter()
                    .filter(|w| w.exhausted() && w.matches_model(&a.provider, upstream))
                    .filter_map(|w| w.reset_at)
                    .max();
                if let Some(reset) = reset {
                    scope_resets.insert((tool.provider.clone(), tool.account_id.clone(), model.clone()), reset);
                }
            }
        }
        fresh.push(a);
    }
    // Pauses that need a person outlive the process: without this a restart
    // would put a lane the operator was asked to fix straight back on the
    // market, which is exactly the flapping the breaker exists to stop.
    let persisted = match store.list_lane_pauses().await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "pool rebuild could not read persisted pauses");
            return;
        }
    };
    for (provider, account_id, model, reason, _, _) in &persisted {
        // 1.8.3 stored a proxy failure on only the first failed model.
        // Read that legacy row as an account hold, including new models.
        let reason = PauseReason::parse(reason);
        if reason == Some(PauseReason::ProxyError) || (model.is_empty() && match reason {
            Some(PauseReason::TosViolation) => provider == "antigravity",
            Some(PauseReason::VerificationRequired) => provider == "antigravity" || asale_protocol::ids::is_claude_family(provider),
            _ => false,
        }) {
            if let Some(account) = fresh.iter_mut().find(|a| &a.provider == provider && &a.account_id == account_id) {
                // Seed a cold account. For a live account set_accounts preserves the latest
                // decision, including an explicit resume while this snapshot was being read.
                if account.account_pause.is_none() || model.is_empty() {
                    account.account_pause = reason;
                }
            }
        }
    }
    // The poll's reading of each account that has a `Credits` pause: read here
    // because the pool lock below is synchronous.
    let mut credit_signals: std::collections::HashMap<(String, String), CreditsSignal> =
        std::collections::HashMap::new();
    for (provider, account_id, _, reason, _, _) in &persisted {
        if reason == PauseReason::Credits.as_str() {
            let key = (provider.clone(), account_id.clone());
            if !credit_signals.contains_key(&key) {
                if let Some(sig) = read_credits_signal(store, provider, account_id).await {
                    credit_signals.insert(key, sig);
                }
            }
        }
    }
    let mut lifted_credits: Vec<(String, String, String)> = Vec::new();
    // The cached market prices, judged against each account's band *after*
    // `set_accounts` — that is the call which restores the hysteresis state the
    // verdict is built on, so applying the band before it would forget every
    // pending re-entry on each rebuild (which is once a minute, and on every
    // account edit).
    let ratios = catalog.map(|c| c.ratios).unwrap_or_default();
    if let Ok(mut p) = pool.lock() {
        p.set_accounts(fresh);
        for (provider, account_id, model, reason, err, paused_at) in persisted {
            match PauseReason::parse(&reason) {
                // The one persisted pause with a clock: it runs from when the
                // vendor refused, so a restart (an upgrade, a reboot) neither
                // resets nor extends it. Once over it is simply not restored.
                Some(PauseReason::Unsupported) => {
                    let until = paused_at + asale_client_core::pool::COOLDOWN_UNSUPPORTED_SECS;
                    if until > now_secs() {
                        p.pause_lane(&provider, &account_id, &model, PauseReason::Unsupported, until);
                    }
                }
                // No fixed day off: the five-minute poll reads whether the
                // account has extra usage turned on, and the lane comes back
                // the moment it is (or the model's window rolls over).
                Some(PauseReason::Credits) => {
                    let sig = credit_signals.get(&(provider.clone(), account_id.clone()));
                    let scope_reset = scope_resets
                        .get(&(provider.clone(), account_id.clone(), model.clone()))
                        .copied();
                    match credits_resume_at(paused_at, sig, scope_reset, now_secs()) {
                        Some(until) => {
                            p.pause_lane(&provider, &account_id, &model, PauseReason::Credits, until);
                        }
                        None => {
                            p.lift_pause(&provider, &account_id, &model, PauseReason::Credits);
                            lifted_credits.push((provider, account_id, model));
                        }
                    }
                }
                Some(PauseReason::TosViolation | PauseReason::VerificationRequired | PauseReason::ProxyError) => {} // already applied to the account above
                Some(PauseReason::Blocked) => p.restore_blocked_lane(&provider, &account_id, &model, &err),
                Some(r) => p.pause_lane(&provider, &account_id, &model, r, 0),
                None => {}
            }
        }
        p.apply_prices(&ratios, now_secs());
    }
    for (provider, account_id, model) in lifted_credits {
        tracing::info!(provider, account_id, model, "usage credits pause over; lane back on the market");
        let _ = store.clear_lane_pause(&provider, &account_id, &model).await;
    }
}

/// The quota poll's last reading of whether an account may spend usage
/// credits (`organization.has_extra_usage_enabled` on the Claude profile).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CreditsSignal {
    /// When it was last read.
    pub at: i64,
    pub enabled: bool,
    /// When the current value was first seen; 0 for the very first reading,
    /// which cannot tell whether the value changed.
    pub since: i64,
}

pub(crate) fn credits_key(provider: &str, account_id: &str) -> String {
    format!("credits:{provider}:{account_id}")
}

pub(crate) async fn read_credits_signal(store: &LocalStore, provider: &str, account_id: &str) -> Option<CreditsSignal> {
    let raw = store.get_setting(&credits_key(provider, account_id)).await.ok().flatten()?;
    serde_json::from_str(&raw).ok()
}

/// When a `Credits` pause should end; `None` means now.
///
///   * extra usage switched on after the refusal → back at once;
///   * the model's own window rolls over → back then (the vendor asks for
///     credits only once the included allowance is spent);
///   * otherwise a backstop: longer when a reading after the refusal still
///     says "off", so a lane nobody fixes is not retried every few hours.
pub(crate) fn credits_resume_at(paused_at: i64, sig: Option<&CreditsSignal>, scope_reset: Option<i64>, now: i64) -> Option<i64> {
    use asale_client_core::pool::{COOLDOWN_CREDITS_CONFIRMED_SECS, COOLDOWN_CREDITS_SECS};
    let read_after = sig.filter(|s| s.at > paused_at);
    if read_after.is_some_and(|s| s.enabled && s.since > paused_at) {
        return None;
    }
    let backstop = match read_after {
        Some(s) if !s.enabled => paused_at + COOLDOWN_CREDITS_CONFIRMED_SECS,
        _ => paused_at + COOLDOWN_CREDITS_SECS,
    };
    let until = scope_reset.map_or(backstop, |r| r.min(backstop));
    (until > now).then_some(until)
}

/// Drain lane state changes: persist the ones a person has to clear, then push
/// the new offering to the gateway (spec §4.5 recovery).
///
/// The nudge is the whole point. A lane this device has paused but never
/// re-declared stays in the gateway's rotation for up to a full refresh
/// interval, and every request routed there in the meantime fails, costs the
/// consumer a failover and this device a reputation hit.
pub fn spawn_lane_loop(
    store: Arc<LocalStore>,
    publisher: Arc<tokio::sync::RwLock<Option<PublisherHandle>>>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<LaneEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev.paused.as_deref().and_then(PauseReason::parse) {
                Some(r) if r.requires_user() || matches!(r, PauseReason::Unsupported | PauseReason::Credits) => {
                    tracing::warn!(
                        provider = %ev.provider, account = %ev.account_id, model = %ev.model,
                        "lane paused ({}) — {}: {}", r.as_str(),
                        match r {
                            PauseReason::Unsupported => "retries in a day",
                            PauseReason::Credits => "lifted once the quota poll sees credits",
                            _ => "waiting for the operator",
                        },
                        ev.last_error
                    );
                    // One account-wide row (empty model) also covers future models.
                    let model = if matches!(r, PauseReason::TosViolation | PauseReason::VerificationRequired | PauseReason::ProxyError) { "" } else { &ev.model };
                    if let Err(error) = store.set_lane_pause(&ev.provider, &ev.account_id, model, r.as_str(), &ev.last_error, now_secs()).await {
                        tracing::error!(provider = %ev.provider, account = %ev.account_id, %error, "could not persist pause");
                    }
                }
                Some(r) => tracing::info!(
                    provider = %ev.provider, model = %ev.model,
                    "lane paused ({}) — resumes on its own", r.as_str()
                ),
                None => {}
            }
            if let Some(h) = publisher.read().await.as_ref() {
                h.nudge();
            }
        }
    })
}

/// Wake up exactly when a lane becomes serviceable again and re-declare.
///
/// The clocks that bring capacity back on their own are a lane's own
/// `resume_at` (a rate limit's reset, a cooldown rung), the UTC day rollover
/// that clears the per-account daily sell caps, and the platform listing a
/// model it was not trading before. The first two are known instants, so
/// waiting for the 60s periodic re-declaration to stumble over them just
/// leaves capacity idle and the seller unpaid for up to a minute; the third is
/// polled on `CATALOG_TTL`.
///
/// The fourth clock is the market's own: a model's price moving in or out of
/// an account's price band changes what this device is offering without
/// anything local having happened at all, so the prices are polled on
/// `PRICE_TTL` and a changed verdict is pushed the same way a cooldown is.
pub fn spawn_recovery_loop(
    store: Arc<LocalStore>,
    pool: Arc<StdMutex<AccountPool>>,
    publisher: Arc<tokio::sync::RwLock<Option<PublisherHandle>>>,
    server_api_base: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let now = now_secs();
            let lane_at = pool.lock().ok().and_then(|p| p.next_auto_resume(now));
            let midnight = next_utc_midnight(now);
            // Cap the sleep so a lane that starts cooling *after* we computed
            // this still gets a timely wake-up.
            let wake = lane_at.unwrap_or(i64::MAX).min(midnight).min(now + 60);
            let delay = (wake - now).max(1) as u64;
            tokio::time::sleep(Duration::from_secs(delay)).await;

            // A model the platform started (or stopped) trading changes which
            // lanes exist at all, so this has to land before the rebuild.
            let mut catalog_changed = false;
            if catalog_is_stale(&store).await {
                match refresh_sellable_catalog(&store, &server_api_base).await {
                    Ok(changed) => catalog_changed = changed,
                    Err(e) => tracing::warn!("sellable catalog refresh failed: {e}"),
                }
            }

            // The market repriced: a lane can cross its account's band in
            // either direction without anything on this device changing.
            if prices_are_stale(&store).await {
                if let Err(e) = refresh_market_prices(&store, &server_api_base).await {
                    tracing::warn!("market price refresh failed: {e}");
                }
            }

            let withheld_before = withheld_lanes(&pool);
            // Recompute quota/daily-cap headroom, then let the pool decide
            // whether anything actually became serviceable.
            rebuild_pool(&store, &pool).await;
            let withheld_after = withheld_lanes(&pool);
            let ready = pool
                .lock()
                .map(|p| p.lane_views(now_secs()).iter().any(|v| v.status == "selling"))
                .unwrap_or(false);
            if withheld_before != withheld_after {
                tracing::info!(
                    withheld = withheld_after.len(),
                    "price band verdict changed — re-declaring what this device is offering"
                );
            }
            // A catalog change must be pushed even when nothing is serving:
            // withdrawing a model the platform dropped is exactly as urgent as
            // announcing one it added. So is a lane the price band has just
            // taken out — leaving it advertised is how a device ends up selling
            // at a price its operator refused.
            if ready || catalog_changed || withheld_before != withheld_after {
                if let Some(h) = publisher.read().await.as_ref() {
                    h.nudge();
                }
            }
        }
    })
}

/// The lanes currently held back on price, as a sorted set of
/// `provider:account:model` — compared across a rebuild to tell whether the
/// market moved this device's offering.
fn withheld_lanes(pool: &StdMutex<AccountPool>) -> std::collections::BTreeSet<String> {
    let Ok(p) = pool.lock() else { return Default::default() };
    p.lane_views(now_secs())
        .into_iter()
        .filter(|v| v.status == "withheld")
        .map(|v| format!("{}:{}:{}", v.provider, v.account_id, v.model))
        .collect()
}

/// Start of the next UTC day, in unix seconds.
fn next_utc_midnight(now: i64) -> i64 {
    const DAY: i64 = 86_400;
    now - now.rem_euclid(DAY) + DAY
}

// ── RecordSink: per-task metering into provider_records ─────────────────────

struct StoreRecordSink {
    store: Arc<LocalStore>,
    pool: Arc<StdMutex<AccountPool>>,
    lanes: LaneSender,
}

#[async_trait]
impl RecordSink for StoreRecordSink {
    async fn record(&self, task_id: &str, provider: &str, account_id: &str, model: &str, usage: &Usage, status: &str) {
        let _ = self
            .store
            .insert_provider_record(
                task_id,
                provider,
                account_id,
                model,
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens,
                usage.cache_write_tokens,
                status,
            )
            .await;
    }

    /// Codex states its remaining quota on every accepted response, and xAI
    /// volunteers an `x-ratelimit-*` block on its own. Serving a task is
    /// therefore a free reading of the seller's own subscription, and banking it
    /// here is what keeps the Limits page current without paying for a probe —
    /// for xAI, whose subscription answers no usage endpoint at all, it is the
    /// only reading there is.
    async fn observe_quota(&self, provider: &str, account_id: &str, headers: &std::collections::BTreeMap<String, String>) {
        if !crate::commands::usage::record_quota_headers(&self.store, provider, account_id, headers).await {
            return;
        }
        let gate = crate::commands::usage::account_quota_gate(&self.store, provider, account_id, now_secs()).await;
        let changed = self.pool.lock().is_ok_and(|mut pool| {
            let snapshot_end = gate.as_ref().map_or(0, |(_, at)| at + crate::commands::usage::GATE_SNAPSHOT_MAX_AGE);
            pool.update_sell_window(provider, account_id, gate.as_ref().map(|(g, _)| g), snapshot_end)
        });
        if changed {
            let _ = self.lanes.send(LaneEvent {
                provider: provider.into(),
                account_id: account_id.into(),
                model: String::new(),
                paused: None,
                last_error: String::new(),
            });
        }
    }
}

// ── Public entry points (called by commands.rs) ─────────────────────────────

/// Start the publisher session. Returns the handle whose state the UI polls.
pub async fn start(state: &AppState) -> anyhow::Result<PublisherHandle> {
    // Fail fast if not signed in — the device can't register otherwise.
    if keychain::get("access_token")?.is_none() {
        anyhow::bail!("sign in before publishing");
    }
    let lane_tx = state.lane_tx.clone();
    let cfg_src: Arc<dyn ConfigSource> = Arc::new(RestConfigSource {
        pool: state.pool.clone(),
        server_api_base: state.cfg.server_api_base.clone(),
        gateway_ws_url: state.cfg.gateway_ws_url.clone(),
        device_id: state.device_id(),
        device_pubkey: state.identity().public_key_b64(),
        identity: state.identity(),
        store: state.store.clone(),
    });

    // Declare against what the platform trades *now*, not what it traded when
    // the daemon last polled — going on the market is exactly the moment a
    // stale catalog would cost the seller a lane.
    if catalog_is_stale(&state.store).await {
        if let Err(e) = refresh_sellable_catalog(&state.store, &state.cfg.server_api_base).await {
            tracing::warn!("sellable catalog refresh failed, using the cached set: {e}");
        }
    }
    // And against what the market pays *now*, for the same reason: going on the
    // market judging the price bands against a ten-minute-old price is how a
    // device sells a window at a price its operator had ruled out.
    if prices_are_stale(&state.store).await {
        if let Err(e) = refresh_market_prices(&state.store, &state.cfg.server_api_base).await {
            tracing::warn!("market price refresh failed, using the cached prices: {e}");
        }
    }
    // Make sure the pool reflects the current account set before serving.
    rebuild_pool(&state.store, &state.pool).await;
    // Resolved before the socket opens, and fatal when absent: a build with no
    // pinned gateway key cannot tell an authorized dispatch from a forged one,
    // and the cost of guessing wrong is the user's own subscription.
    let deps = PublisherDeps::with_pinned_quota_key(
        state.identity(),
        Arc::new(PoolTokens {
            pool: state.pool.clone(),
            lanes: Some(lane_tx.clone()),
            store: Some(state.store.clone()),
        }),
        Arc::new(PoolSupplySource { store: state.store.clone(), pool: state.pool.clone() }),
        Some(Arc::new(StoreRecordSink {
            store: state.store.clone(),
            pool: state.pool.clone(),
            lanes: lane_tx.clone(),
        })),
        Some(Arc::new(GatewayLaneControl {
            pool: state.pool.clone(),
            lanes: Some(lane_tx),
            certification_wakeup: Some(state.certification_wakeup.clone()),
        })),
    )?;

    Ok(spawn_publisher(cfg_src, deps))
}

/// The token-refresh loop (spec §3.4): every minute, renew any subscription
/// access token nearing expiry using its refresh token, persisting the result.
/// Also rebuilds the account pool so quota estimates and refreshed expiries
/// propagate into selection (spec §4).
pub fn spawn_refresh_loop(store: Arc<LocalStore>, pool: Arc<StdMutex<AccountPool>>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            if let Err(e) = refresh_due_tokens(&store, &pool).await {
                tracing::warn!("token refresh cycle error: {e}");
            }
            rebuild_pool(&store, &pool).await;
        }
    })
}

async fn refresh_due_tokens(store: &LocalStore, pool: &Arc<StdMutex<AccountPool>>) -> anyhow::Result<()> {
    let tools = store.list_tools().await?;
    let now = now_secs();
    for tool in tools {
        if !asale_protocol::PROVIDERS.iter().any(|p|p.id==tool.provider&&p.offered_by_default){continue;}
        let claude = asale_protocol::ids::is_claude_family(&tool.provider);
        if claude && !crate::claude_refresh::eligible(&tool) {
            continue;
        }
        let adapter = match adapter_for(&tool.provider) {
            Some(a) => a,
            None => continue,
        };
        let exp: Option<i64> = store
            .get_setting(&exp_key(&tool.provider, &tool.account_id))
            .await?
            .and_then(|s| s.parse().ok());
        if !discovery::needs_refresh(exp, adapter.refresh_lead(), now) {
            continue;
        }
        let refresh_token = match keychain::get(&keychain::refresh_ref(&tool.provider, &tool.account_id))? {
            Some(r) if !r.is_empty() => r,
            _ => continue,
        };
        let refreshed = if claude {
            match crate::claude_refresh::refresh(store, &tool, adapter.as_ref(), &refresh_token, now).await? {
                Some(t) => Ok(t),
                None => continue,
            }
        } else {
            adapter.refresh_account(&refresh_token, &tool.sell_proxy).await
        };
        match refreshed {
            Ok(t) => {
                if !claude {
                    persist_refresh(store, &tool.provider, &tool.account_id, &t).await?;
                    write_back_shared_credential(&tool, &t, &refresh_token, now).await;
                }
                // The vendor just handed us a working token for this account,
                // which is a direct answer to whatever `auth` pause the old one
                // earned. Cleared on disk before the pool, because the rebuild
                // at the end of this tick re-applies the persisted rows.
                let cleared = store
                    .clear_lane_pause_reason(&tool.provider, &tool.account_id, "auth")
                    .await
                    .unwrap_or_default();
                let in_pool = pool
                    .lock()
                    .map(|mut p| p.clear_auth_failure(&tool.provider, &tool.account_id))
                    .unwrap_or_default();
                if !cleared.is_empty() || !in_pool.is_empty() {
                    tracing::info!(
                        provider = %tool.provider, account = %tool.account_id,
                        "token refresh succeeded — clearing the account's authentication pause"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(provider = %tool.provider, "refresh failed: {e}");
                // Google said the refresh token itself is dead (invalid_grant,
                // revoked, unauthorized_client …): no retry will ever work, so
                // every lane of the account comes off the market with an `auth`
                // pause until the operator signs in again — the same verdict
                // CLIProxyAPI reaches with its terminal-grant classification.
                // Persisted, so the rebuild at the end of this tick applies it.
                if let Some(tg) = e.downcast_ref::<asale_client_core::antigravity_error::TerminalGrant>() {
                    let models: Vec<String> = pool
                        .lock()
                        .map(|p| {
                            p.lane_views(now)
                                .into_iter()
                                .filter(|v| v.provider == tool.provider && v.account_id == tool.account_id)
                                .map(|v| v.model)
                                .collect()
                        })
                        .unwrap_or_default();
                    let detail = tg.to_string();
                    for m in &models {
                        if let Err(error) = store
                            .set_lane_pause(&tool.provider, &tool.account_id, m, PauseReason::Auth.as_str(), &detail, now)
                            .await
                        {
                            tracing::error!(provider = %tool.provider, account = %tool.account_id, %error, "could not persist auth pause");
                        }
                    }
                    tracing::warn!(
                        provider = %tool.provider, account = %tool.account_id, lanes = models.len(),
                        "refresh token rejected ({}) — account paused until it signs in again", tg.code
                    );
                }
            }
        }
    }
    Ok(())
}

/// Put a refreshed token back into the CLI files an imported account came from.
///
/// Claude Code owns its own refresh token. Its stores are never written here.
///
/// Best-effort by design: every failure here leaves asale itself working (it has
/// the token) and is reported rather than propagated, because a credential file
/// asale does not recognize is one it must not overwrite with a guess.
///
/// Accounts asale logged in itself (`origin = "oauth"`) share nothing and are
/// skipped — writing into a CLI's directory then would be asale reaching into
/// files that are not its business.
async fn write_back_shared_credential(
    tool: &asale_client_core::store::ToolRow,
    t: &RefreshedToken,
    old_refresh: &str,
    now: i64,
) {
    if asale_protocol::ids::is_claude_family(&tool.provider) || tool.origin.as_deref() != Some("import") {
        return;
    }
    // `sources` lists every store this one account was found in; a
    // `keychain:<service>` entry is not a path we can write.
    let paths: Vec<String> = tool
        .sources
        .iter()
        .chain(tool.source.iter())
        .filter(|s| !s.starts_with("keychain:") && *s != "oauth")
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if paths.is_empty() {
        tracing::warn!(
            provider = %tool.provider, account = %tool.account_id,
            "refreshed a credential shared with the local CLI but found no file to write it back to — \
             that CLI will be signed out; import it again or sign in to it once more"
        );
        return;
    }

    let (provider, account) = (tool.provider.clone(), tool.account_id.clone());
    let (access, refresh, expires_at) = (t.access_token.clone(), t.refresh_token.clone(), t.expires_at);
    let old_refresh = old_refresh.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        for path in paths {
            let cred = asale_client_core::cli_import::RefreshedCred {
                access_token: &access,
                refresh_token: refresh.as_deref(),
                expires_at,
                now_secs: now,
            };
            // C1: the file is written only while it still holds *this* login.
            // `sources` is a snapshot from import time; the user may have run
            // `claude login` as somebody else since, and writing A's tokens
            // into B's file signs the user's own CLI back into A.
            let written = std::fs::read_to_string(&path)
                .map_err(anyhow::Error::from)
                .and_then(|raw| {
                    let cur = asale_client_core::cli_import::parse_for(&provider, &raw)?;
                    let same_login = cur.refresh_token.as_deref() == Some(old_refresh.as_str())
                        || cur.account_hint.as_deref() == Some(account.as_str());
                    anyhow::ensure!(same_login, "the file now holds another login; not writing");
                    asale_client_core::cli_import::patch_cli_credentials(&provider, &raw, cred)
                })
                .and_then(|body| crate::tool_config::write_atomic(std::path::Path::new(&path), &body));
            match written {
                Ok(()) => tracing::info!(provider = %provider, account = %account, %path, "wrote the refreshed token back to the CLI"),
                Err(e) => tracing::warn!(
                    provider = %provider, account = %account, %path,
                    "could not write the refreshed token back; that CLI will be signed out: {e}"
                ),
            }
        }
    })
    .await;
}

/// Persist a refreshed token set into the secret store + local store (spec §3.4).
pub async fn persist_refresh(
    store: &LocalStore,
    provider: &str,
    account_id: &str,
    t: &RefreshedToken,
) -> anyhow::Result<()> {
    keychain::set(&keychain::token_ref(provider, account_id), &t.access_token)?;
    if provider == "codex" {
        store.delete_setting(&crate::commands::usage::codex_login_expired_key(account_id)).await?;
    }
    if let Some(r) = &t.refresh_token {
        keychain::set(&keychain::refresh_ref(provider, account_id), r)?;
    }
    if let Some(exp) = t.expires_at {
        store.set_setting(&exp_key(provider, account_id), &exp.to_string()).await?;
    }
    Ok(())
}

pub fn exp_key(provider: &str, account_id: &str) -> String {
    format!("tokexp:{provider}:{account_id}")
}

/// Settings key for the id the *vendor* knows this account by, when its upstream
/// requires that id to travel alongside the bearer.
///
/// Codex is the case that forced it: `chatgpt.com/backend-api/codex` answers a
/// request with no `chatgpt-account-id` header with 401, which the pool reads as
/// a dead login and takes the whole account off the market. It is not a secret —
/// same class of per-account metadata as the token expiry above — so it lives in
/// `settings` rather than the secret store.
pub fn upstream_acct_key(provider: &str, account_id: &str) -> String {
    format!("upacct:{provider}:{account_id}")
}

/// Every per-account settings row this daemon writes, for `remove_account` to
/// delete (C6). A stale snapshot or entitlement cache would otherwise greet the
/// same account when it is connected again.
pub fn account_setting_keys(provider: &str, account_id: &str) -> Vec<String> {
    let mut keys = vec![
        exp_key(provider, account_id),
        format!("plan:{provider}:{account_id}"),
        upstream_acct_key(provider, account_id),
        crate::commands::usage::quota_snapshot_key(provider, account_id),
        crate::session::session_key(account_id),
        codex_entitlement_key(account_id),
        codex_entitlement_retry_key(account_id),
        crate::commands::usage::codex_login_expired_key(account_id),
        custom_models_key(provider, account_id),
    ];
    if provider == "codex" {
        keys.push(crate::commands::usage::codex_plan_header_key(account_id));
    }
    if provider == "antigravity" {
        keys.push(format!("antigravity_models:{account_id}"));
        keys.push(antigravity_retry_key(account_id));
    }
    keys
}

fn now_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn market_refresh_deduplicates_and_revalidates_persisted_data() {
        use axum::{http::{HeaderMap, StatusCode}, response::IntoResponse, routing::get, Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let handler = move |headers: HeaderMap| {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                assert!(headers["accept-encoding"].to_str().unwrap().contains("gzip"));
                if headers.get("if-none-match").is_some() {
                    assert_eq!(headers["if-none-match"], r#"W/"v1""#);
                    return StatusCode::NOT_MODIFIED.into_response();
                }
                ([("etag", r#"W/"v1""#)], Json(json!({"models":[{
                    "model":"test", "provider":"openai", "modality":"text", "ratio":0.42,
                    "split_pct":33
                }]}))).into_response()
            }
        };
        let router = Router::new().route("/api/v1/market/catalog", get(handler.clone()))
            .route("/api/v1/market/ratios", get(handler.clone()))
            .route("/old/api/v1/market/models", get(handler))
            .route("/busy/api/v1/market/catalog", get(|| async { StatusCode::TOO_MANY_REQUESTS }))
            .route("/busy/api/v1/market/models", get(|| async { StatusCode::OK }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let store = LocalStore::open_memory().await.unwrap();
        let (a,b,c) = tokio::join!(refresh_sellable_catalog(&store, &base),
            refresh_sellable_catalog(&store, &base), refresh_market_prices(&store, &base));
        assert_ne!(a.unwrap(), b.unwrap());
        c.unwrap();
        refresh_market_prices(&store, &base).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let mut old = load_catalog(&store).await.unwrap();
        old.fetched_at = 1;
        old.priced_at = 1;
        store.set_setting(CATALOG_KEY, &serde_json::to_string(&old).unwrap()).await.unwrap();
        assert!(!refresh_sellable_catalog(&store, &base).await.unwrap());
        refresh_market_prices(&store, &base).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        let revalidated = load_catalog(&store).await.unwrap();
        assert_eq!(revalidated.splits["test"], 33);
        assert_eq!(revalidated.ratios["test"], 42);
        assert!(!catalog_is_stale(&store).await && !prices_are_stale(&store).await);
        let legacy = format!("{base}/old");
        refresh_sellable_catalog(&store, &legacy).await.unwrap();
        refresh_market_prices(&store, &legacy).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        assert!(load_catalog(&store).await.unwrap().catalog_tag.is_none());
        let err = refresh_sellable_catalog(&store, &format!("{base}/busy")).await.unwrap_err();
        assert!(err.to_string().contains("429"));
        server.abort();
    }

    /// The three ways a row says "no split" must read the same, and a catalog
    /// cached by a client that predates segments must still load.
    #[test]
    fn a_split_price_is_optional_on_every_catalog_row() {
        use super::{row_split_pct, SellableCatalog};
        use serde_json::json;
        assert_eq!(row_split_pct(&json!({"model": "m", "split_pct": 40})), Some(40));
        assert_eq!(row_split_pct(&json!({"model": "m", "split_pct": null})), None);
        assert_eq!(row_split_pct(&json!({"model": "m", "provider": "platform"})), None);
        assert_eq!(row_split_pct(&json!({"model": "m", "split_pct": "40"})), None);
        assert_eq!(row_split_pct(&json!({"model": "m", "split_pct": 0})), None);
        assert_eq!(row_split_pct(&json!({"model": "m", "split_pct": 1})), None);
        let old: SellableCatalog =
            serde_json::from_str(r#"{"fetched_at":1,"by_provider":{},"ratios":{"m":30},"priced_at":2}"#).unwrap();
        assert!(old.splits.is_empty());
    }

    #[test]
    fn a_credits_pause_follows_the_polled_signal_not_a_fixed_day() {
        use super::{credits_resume_at, CreditsSignal};
        use asale_client_core::pool::{COOLDOWN_CREDITS_CONFIRMED_SECS, COOLDOWN_CREDITS_SECS};
        let paused = 10_000;
        let now = paused + 300;
        // Nothing read yet: the short backstop.
        assert_eq!(credits_resume_at(paused, None, None, now), Some(paused + COOLDOWN_CREDITS_SECS));
        // Switched on after the refusal → back at once.
        let on = CreditsSignal { at: now, enabled: true, since: now };
        assert_eq!(credits_resume_at(paused, Some(&on), None, now), None);
        // Already on before the refusal (the first-ever read has since=0):
        // not proof anything changed, so wait for the backstop.
        let on_before = CreditsSignal { at: now, enabled: true, since: 0 };
        assert_eq!(credits_resume_at(paused, Some(&on_before), None, now), Some(paused + COOLDOWN_CREDITS_SECS));
        // Confirmed off after the refusal: the long backstop…
        let off = CreditsSignal { at: now, enabled: false, since: 0 };
        assert_eq!(credits_resume_at(paused, Some(&off), None, now), Some(paused + COOLDOWN_CREDITS_CONFIRMED_SECS));
        // …unless the model's own window rolls over first.
        assert_eq!(credits_resume_at(paused, Some(&off), Some(paused + 3600), now), Some(paused + 3600));
        // A reading from before the pause says nothing about it.
        let stale = CreditsSignal { at: paused - 1, enabled: true, since: paused - 1 };
        assert_eq!(credits_resume_at(paused, Some(&stale), None, now), Some(paused + COOLDOWN_CREDITS_SECS));
        // Past due: lifted.
        assert_eq!(credits_resume_at(paused, None, None, paused + COOLDOWN_CREDITS_SECS), None);
    }

    #[tokio::test]
    async fn antigravity_rejection_withdraws_cached_supply_but_timeout_does_not() {
        let store = LocalStore::open_memory().await.unwrap();
        let account = asale_client_core::antigravity::Account { project: "p".into(), models: vec!["gemini-3.5-flash".into()], ..Default::default() };
        save_antigravity_listing(&store, "test", &account).await.unwrap();
        record_antigravity_refresh(&store, "test", Err(anyhow::anyhow!("connection timed out"))).await;
        let raw = store.get_setting("antigravity_models:test").await.unwrap().unwrap();
        assert_eq!(serde_json::from_str::<AntigravityListing>(&raw).unwrap().account.models.len(), 1);
        record_antigravity_refresh(&store, "test", Err(anyhow::anyhow!("UNSUPPORTED_CLIENT: migrate"))).await;
        let raw = store.get_setting("antigravity_models:test").await.unwrap().unwrap();
        assert!(serde_json::from_str::<AntigravityListing>(&raw).unwrap().account.models.is_empty());
    }

    #[tokio::test]
    async fn antigravity_rate_limit_delays_the_next_catalog_refresh() {
        let store = LocalStore::open_memory().await.unwrap();
        let reset = now_secs() + 120;
        let error = asale_client_core::antigravity::ApiError {
            status: 429,
            detail: "quota exhausted".into(),
            reset_at: Some(reset),
        };
        record_antigravity_refresh(&store, "test", Err(error.into())).await;
        let key = antigravity_retry_key("test");
        assert_eq!(store.get_setting(&key).await.unwrap(), Some(reset.to_string()));
    }

    #[tokio::test]
    async fn antigravity_project_is_leased_with_the_cached_model_catalog() {
        let store = LocalStore::open_memory().await.unwrap();
        let provider = "antigravity";
        let model = "claude-opus-5-5";
        store.upsert_tool(provider, "test", "unused", &["oauth"], "oauth").await.unwrap();
        store.set_tool_sell(provider, "test", true, 0).await.unwrap();
        let catalog = SellableCatalog {
            fetched_at: now_secs(),
            by_provider: [(provider.into(), vec![model.into()])].into(),
            ..Default::default()
        };
        store.set_setting(CATALOG_KEY, &serde_json::to_string(&catalog).unwrap()).await.unwrap();
        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));

        for (project, expected) in [("projects/asale-test", Some("asale-test")), ("outside-of-project", None)] {
            let account = asale_client_core::antigravity::Account {
                project: project.into(),
                models: vec![model.into()],
                ..Default::default()
            };
            save_antigravity_listing(&store, "test", &account).await.unwrap();
            rebuild_pool(&store, &pool).await;
            let picked = pool.lock().unwrap().pick_for_sale(provider, model, None, now_secs());
            assert_eq!(picked.and_then(|lease| lease.antigravity_project).as_deref(), expected);
        }
    }

    #[test]
    fn antigravity_retired_ids_sell_under_their_own_id_but_route_to_the_target() {
        let account = asale_client_core::antigravity::Account {
            project: "p".into(),
            models: vec!["gemini-3.1-pro".into()],
            deprecated: std::collections::BTreeMap::from([("gemini-3-pro".into(), "gemini-3.1-pro".into())]),
        };
        let tradable = vec!["gemini-3.1-pro".to_string(), "gemini-3-pro".to_string()];
        assert_eq!(antigravity_aliases(&account, &tradable), std::collections::BTreeMap::from([
            ("gemini-3-pro".to_string(), "gemini-3.1-pro".to_string()),
            ("gemini-3.1-pro".to_string(), "gemini-3.1-pro".to_string()),
        ]));
        // An unpriced retired id is not offered at all.
        assert_eq!(antigravity_aliases(&account, &tradable[..1]).len(), 1);
    }

    #[test]
    fn antigravity_offers_only_discovered_and_priced_text_models() {
        let catalog = Some(SellableCatalog {
            fetched_at: 1,
            by_provider: std::collections::BTreeMap::from([
                ("antigravity".into(), vec!["gemini-3.5-flash".into(), "claude-sonnet-4-5".into()]),
                ("openrouter".into(), vec!["unrelated-image-model".into()]),
            ]),
            ..Default::default()
        });
        assert!(sellable_models(&catalog, "antigravity", None).is_empty());
        assert!(sellable_models(&catalog, "antigravity", Some(&[])).is_empty());
        let discovered = vec!["gemini-3.5-flash".into(), "unrelated-image-model".into()];
        assert_eq!(sellable_models(&catalog, "antigravity", Some(&discovered)), vec!["gemini-3.5-flash"]);
    }

    #[test]
    fn moonshot_api_requires_live_entitlements_and_drops_retired_models() {
        let granted = vec!["kimi-k2.6".to_string(), "kimi-k2-thinking".to_string()];
        let catalog = Some(SellableCatalog {
            fetched_at: 1,
            by_provider: std::collections::BTreeMap::from([("kimi_api".into(),
                vec!["kimi-k2.6".into(), "kimi-k2-thinking".into(), "kimi-k3".into()])]),
            ..Default::default()
        });
        assert!(sellable_models(&catalog, "kimi_api", None).is_empty());
        assert_eq!(sellable_models(&catalog, "kimi_api", Some(&granted)), vec!["kimi-k2.6"]);
        assert_eq!(sellable_models(&None, "kimi_api", Some(&granted)), vec!["kimi-k2.6"]);
    }

    use super::*;

    /// A listing is the catalog intersected with an endpoint's models, so a
    /// catalog that moved invalidates it however young it is. Without the
    /// floor the TTL alone decides and a model that landed a minute ago is
    /// unsellable for the rest of the hour.
    #[test]
    fn a_listing_indexed_against_an_older_catalog_is_not_fresh() {
        let now = 10_000;
        let l = |at| CustomListing { fetched_at: at, ..Default::default() };
        assert!(listing_is_fresh(&l(now - 60), 0, now), "no catalog change: the TTL decides");
        assert!(listing_is_fresh(&l(now - 60), now - 120, now), "indexed after the change: still good");
        assert!(!listing_is_fresh(&l(now - 60), now - 30, now), "indexed before the change: must re-probe");
        assert!(!listing_is_fresh(&l(now - CUSTOM_MODELS_TTL - 1), 0, now), "expired by the TTL");
    }

    /// A catalog with two vendors' models under their credential families.
    fn catalog() -> Option<SellableCatalog> {
        let mut by_provider = std::collections::BTreeMap::new();
        by_provider.insert("claude".to_string(), vec!["claude-opus-5".to_string()]);
        by_provider.insert("codex".to_string(), vec!["gpt-5.5".to_string(), "gpt-5.4".to_string()]);
        Some(SellableCatalog { fetched_at: 1, by_provider, ..Default::default() })
    }

    /// Account failures require a fingerprint, even from legacy gateways.
    #[test]
    fn a_gateway_pause_names_a_provider_and_spares_the_others() {
        let mut codex = AccountRuntime::new("codex", "me@x", "codex:me@x").with_models(["gpt-5.6-luna"]);
        codex.sell_enabled = true;
        let mut custom = AccountRuntime::new("custom", "mine", "custom:mine").with_models(["gpt-5.6-luna"]);
        custom.sell_enabled = true;
        let mut pool = AccountPool::new(asale_client_core::Strategy::FillFirst);
        pool.set_accounts(vec![codex, custom]);
        let pool = Arc::new(StdMutex::new(pool));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ctl = GatewayLaneControl { pool: pool.clone(), lanes: Some(tx), certification_wakeup: None };

        asale_client_core::LaneControl::on_lane_pause(&ctl, "gpt-5.6-luna", "repeated_failures", true, "dev-1|codex", &account_fingerprint("codex", "me@x"));
        let mut paused = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            paused.push(ev.provider);
        }
        assert_eq!(paused, ["codex"], "only the named provider's lane is paused");

        asale_client_core::LaneControl::on_lane_pause(&ctl, "gpt-5.6-luna", "repeated_failures", true, "", "");
        let mut paused = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            paused.push(ev.provider);
        }
        assert!(paused.is_empty(), "unattributed failures cannot pause a seller");
    }

    /// An auth failure is the *account's*, and `on_error` takes every lane it
    /// holds off the market for it. Every one of those has to reach the lane
    /// loop, because that loop is what writes the pause to disk — and disk is
    /// what a restart reads. Emitting only the model that happened to fail once
    /// left five of six lanes paused in memory alone, so the next start put them
    /// back on the market to collect the same 401 one buyer at a time.
    #[test]
    fn an_auth_failure_reports_every_lane_of_the_account() {
        for outcome in [TaskOutcome::AuthFailed, TaskOutcome::AccountDisabled] {
            check_account_pause(outcome);
        }
    }

    #[test]
    fn late_disabled_response_keeps_manual_pause_after_login() {
        let mut a = AccountRuntime::new("claude", "a", "claude:a")
            .with_models(["claude-opus-5", "claude-sonnet-5"]);
        a.sell_enabled = true;
        let mut pool = AccountPool::new(asale_client_core::Strategy::FillFirst);
        pool.set_accounts(vec![a]);
        pool.pause_lane("claude", "a", "claude-opus-5", PauseReason::Manual, 0);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let tokens = PoolTokens { pool: Arc::new(StdMutex::new(pool)), lanes: Some(tx), store: None };
        tokens.report("claude", "a", "claude-opus-5", TaskOutcome::AccountDisabled);
        assert_eq!(rx.try_recv().unwrap().model, "claude-sonnet-5");
        assert!(rx.try_recv().is_err());
        let mut pool = tokens.pool.lock().unwrap();
        pool.clear_auth_failure("claude", "a");
        assert!(!pool.any_sellable("claude", "claude-opus-5", now_secs()));
        assert!(pool.any_sellable("claude", "claude-sonnet-5", now_secs()));
    }

    fn check_account_pause(outcome: TaskOutcome) {
        let mut a = AccountRuntime::new("claude", "me@x", "claude:me@x")
            .with_models(["claude-opus-5", "claude-sonnet-5", "claude-haiku-4-5"]);
        a.sell_enabled = true;
        let mut pool = AccountPool::new(asale_client_core::Strategy::FillFirst);
        pool.set_accounts(vec![a]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let tokens = PoolTokens { pool: Arc::new(StdMutex::new(pool)), lanes: Some(tx), store: None };

        tokens.report("claude", "me@x", "claude-opus-5", outcome);

        let mut reported = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            assert_eq!(ev.paused.as_deref(), Some("auth"), "{} came through unpaused", ev.model);
            reported.push(ev.model);
        }
        reported.sort();
        assert_eq!(reported, ["claude-haiku-4-5", "claude-opus-5", "claude-sonnet-5"]);
    }

    #[tokio::test]
    async fn subscription_check_sync_matches_only_unresolved_holds_once() {
        let store = LocalStore::open_memory().await.unwrap();
        for id in ["one", "two"] {
            store.upsert_tool("claude", id, "ref", &["oauth"], "oauth").await.unwrap();
        }
        let pool = StdMutex::new(subscription_check_pool());
        store.insert_provider_record("later", "claude", "two", "opus", 1, 1, 0, 0, "ok").await.unwrap();
        let holds = ["one", "two", "unknown"].map(|id| ("claude".into(), account_fingerprint("claude", id), now_secs() - 3600));
        sync_verification_holds(&store, &pool, "checkpoint", holds.clone().into()).await.unwrap();
        let rows = store.list_lane_pauses().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((&*rows[0].1, &*rows[0].2, &*rows[0].3), ("one", "", "verification_required"));
        assert_eq!(pool.lock().unwrap().account_pause("claude", "one"), Some(PauseReason::VerificationRequired));
        assert_eq!(pool.lock().unwrap().account_pause("claude", "two"), None);
        store.clear_lane_pause_reason("claude", "one", "verification_required").await.unwrap();
        pool.lock().unwrap().clear_account_pause("claude", "one", PauseReason::VerificationRequired);
        sync_verification_holds(&store, &pool, "checkpoint", holds.into()).await.unwrap();
        assert!(store.list_lane_pauses().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn subscription_check_legacy_proxy_row_blocks_new_catalog_but_keeps_manual_pause() {
        let store = LocalStore::open_memory().await.unwrap();
        store.upsert_tool("claude", "one", "ref", &["oauth"], "oauth").await.unwrap();
        store.set_tool_sell("claude", "one", true, 0).await.unwrap();
        store.set_lane_pause("claude", "one", "retired", "proxy_error", "", 1).await.unwrap();
        store.set_lane_pause("claude", "one", "claude-opus-5", "manual", "", 1).await.unwrap();
        store.set_setting(CATALOG_KEY, &serde_json::to_string(&catalog().unwrap()).unwrap()).await.unwrap();
        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "proxy_error");
        store.clear_lane_pause_reason("claude", "one", "proxy_error").await.unwrap();
        pool.lock().unwrap().clear_account_pause("claude", "one", PauseReason::ProxyError);
        rebuild_pool(&store, &pool).await;
        assert_eq!(pool.lock().unwrap().lane_views(now_secs())[0].paused_reason.as_deref(), Some("manual"));
    }

    fn subscription_check_pool() -> AccountPool {
        let mut pool = AccountPool::new(asale_client_core::Strategy::FillFirst);
        pool.set_accounts(["one", "two"].map(|id| {
            let mut account = AccountRuntime::new("claude", id, id).with_models(["claude-opus-5", "claude-haiku-4-5"]);
            account.sell_enabled = true;
            account
        }).into());
        pool
    }

    #[test]
    fn subscription_check_isolated_breaker() {
        let pool = Arc::new(StdMutex::new(subscription_check_pool()));
        let ctl = GatewayLaneControl { pool: pool.clone(), lanes: None, certification_wakeup: None };
        asale_client_core::LaneControl::on_lane_pause(&ctl, "claude-opus-5", "repeated_failures", true, "dev|claude", &account_fingerprint("claude", "one"));
        let pool = pool.lock().unwrap();
        let paused: Vec<_> = pool.lane_views(now_secs()).into_iter().filter(|l| l.paused_reason.is_some()).map(|l| (l.account_id,l.model)).collect();
        assert_eq!(paused, [("one".to_string(), "claude-opus-5".to_string())]);
    }

    #[test]
    fn subscription_check_unknown_account_does_not_break_siblings() {
        let pool = Arc::new(StdMutex::new(subscription_check_pool()));
        let ctl = GatewayLaneControl { pool: pool.clone(), lanes: None, certification_wakeup: None };
        asale_client_core::LaneControl::on_lane_pause(&ctl, "claude-opus-5", "repeated_failures", true, "dev|claude", "");
        let pool = pool.lock().unwrap();
        let paused: Vec<_> = pool.lane_views(now_secs()).into_iter().filter(|l| l.paused_reason.is_some()).map(|l| l.account_id).collect();
        assert!(paused.is_empty(), "unattributed failure paused {paused:?}");
    }

    #[test]
    fn subscription_check_proxy_blocks_only_affected_account() {
        let pool = Arc::new(StdMutex::new(subscription_check_pool()));
        let tokens = PoolTokens { pool: pool.clone(), lanes: None, store: None };
        tokens.report("claude", "one", "claude-opus-5", TaskOutcome::ProxyFailed);
        let mut pool = pool.lock().unwrap();
        for model in ["claude-opus-5", "claude-haiku-4-5"] {
            assert_eq!(pool.pick_for_sale("claude", model, None, now_secs()).unwrap().account_id, "two");
            pool.on_success("claude", "two", model, 1);
        }
    }

    #[test]
    fn subscription_check_proxy_state_is_visible() {
        let pool = Arc::new(StdMutex::new(subscription_check_pool()));
        let tokens = PoolTokens { pool: pool.clone(), lanes: None, store: None };
        tokens.report("claude", "one", "claude-opus-5", TaskOutcome::ProxyFailed);
        let statuses = pool.lock().unwrap().statuses(now_secs());
        assert_eq!(statuses.iter().find(|a| a.account_id=="two").unwrap().status, "available");
        assert_eq!(statuses.iter().find(|a| a.account_id=="one").unwrap().status, "proxy_error");
    }

    #[tokio::test]
    async fn subscription_check_proxy_and_verification_survive_restart_and_new_models() {
        let model = "claude-opus-5";
        let next = "claude-sonnet-5";
        for (outcome, label, reason) in [
            (TaskOutcome::ProxyFailed, "proxy_error", PauseReason::ProxyError),
            (TaskOutcome::VerificationRequired, "verification", PauseReason::VerificationRequired),
        ] {
            let store = Arc::new(LocalStore::open_memory().await.unwrap());
            for id in ["one", "two"] {
                store.upsert_tool("claude", id, "ref", &["oauth"], "oauth").await.unwrap();
                store.set_tool_sell("claude", id, true, 0).await.unwrap();
            }
            let catalog = SellableCatalog {
                fetched_at: now_secs(),
                by_provider: [("claude".into(), vec![model.into(), next.into()])].into(),
                ..Default::default()
            };
            store.set_setting(CATALOG_KEY, &serde_json::to_string(&catalog).unwrap()).await.unwrap();
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let writer = spawn_lane_loop(store.clone(), Default::default(), rx);
            let tokens = PoolTokens { pool: Arc::new(StdMutex::new(subscription_check_pool())), lanes: Some(tx), store: None };
            tokens.report("claude", "one", model, outcome);
            tokens.report("claude", "one", model, TaskOutcome::Success { tokens_used: 1 });
            drop(tokens);
            writer.await.unwrap();
            let rows = store.list_lane_pauses().await.unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!((&*rows[0].1, &*rows[0].2, &*rows[0].3), ("one", "", reason.as_str()));
            // Replace the pool entirely. A newly listed model must also be protected.
            let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
            rebuild_pool(&store, &pool).await;
            let mut pool = pool.lock().unwrap();
            assert_eq!(pool.statuses(now_secs()).iter().find(|a| a.account_id == "one").unwrap().status, label);
            for m in [model, next] {
                assert_eq!(pool.pick_for_sale("claude", m, None, now_secs()).unwrap().account_id, "two");
                pool.on_success("claude", "two", m, 1);
            }
            pool.clear_account_pause("claude", "one", reason);
            assert_eq!(pool.account_pause("claude", "one"), None);
        }
    }

    #[tokio::test]
    async fn antigravity_verification_hands_off_and_persists_only_the_affected_account() {
        let provider = "antigravity";
        let model = "gemini-3.5-flash-lite";
        let mut pool = AccountPool::new(asale_client_core::Strategy::FillFirst);
        pool.set_accounts(["one", "two"].map(|id| {
            let mut account = AccountRuntime::new(provider, id, id).with_models([model, "gemini-helium"]);
            account.sell_enabled = true;
            account
        }).into());
        let store = Arc::new(LocalStore::open_memory().await.unwrap());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = spawn_lane_loop(store.clone(), Default::default(), rx);
        let tokens = PoolTokens { pool: Arc::new(StdMutex::new(pool)), lanes: Some(tx), store: None };
        assert!(tokens.has_alternate(provider, model, "one"));
        tokens.report(provider, "one", model, TaskOutcome::VerificationRequired);
        tokens.report(provider, "one", "gemini-helium", TaskOutcome::Success { tokens_used: 1 });
        {
            let mut pool = tokens.pool.lock().unwrap();
            for m in [model, "gemini-helium"] {
                let picked = pool.pick_for_sale(provider, m, None, now_secs()).unwrap();
                assert_eq!(picked.account_id, "two");
                pool.on_success(provider, "two", m, 1);
            }
            for lane in pool.lane_views(now_secs()).into_iter().filter(|l| l.account_id == "one") {
                assert_eq!(lane.paused_reason.as_deref(), Some("verification_required"));
                assert!(lane.requires_user);
            }
        }
        drop(tokens);
        writer.await.unwrap();
        let rows = store.list_lane_pauses().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((&*rows[0].0, &*rows[0].1, &*rows[0].2, &*rows[0].3), (provider, "one", "", "verification_required"));
    }

    #[tokio::test]
    async fn antigravity_tos_pauses_only_the_named_account_and_survives_catalog_replacement() {
        let provider = "antigravity";
        let seller = "seller";
        let flash = "gemini-3.5-flash";
        let opus = "claude-opus-5-5";
        let next = "claude-sonnet-4-5";
        let store = Arc::new(LocalStore::open_memory().await.unwrap());
        let catalog = SellableCatalog {
            fetched_at: now_secs(),
            by_provider: [(provider.into(), vec![flash.into(), opus.into(), next.into()])].into(),
            ..Default::default()
        };
        store.set_setting(CATALOG_KEY, &serde_json::to_string(&catalog).unwrap()).await.unwrap();
        for id in [seller, "other"] {
            store.upsert_tool(provider, id, "unused", &["oauth"], "oauth").await.unwrap();
            store.set_tool_sell(provider, id, true, 0).await.unwrap();
            save_antigravity_listing(&store, id, &asale_client_core::antigravity::Account {
                project: "test-project".into(), models: vec![flash.into(), opus.into()], ..Default::default()
            }).await.unwrap();
        }
        let pool = Arc::new(StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst)));
        rebuild_pool(&store, &pool).await;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = spawn_lane_loop(store.clone(), Default::default(), rx);
        let tokens = PoolTokens { pool: pool.clone(), lanes: Some(tx), store: None };
        tokens.report(provider, seller, flash, TaskOutcome::Blocked);
        let lanes = pool.lock().unwrap().lane_views(now_secs());
        let sibling = lanes.iter().find(|l| l.account_id == seller && l.model == opus).unwrap();
        assert_eq!(sibling.status, "selling");

        tokens.report(provider, seller, opus, TaskOutcome::AntigravityTosViolation);
        tokens.report(provider, seller, flash, TaskOutcome::Success { tokens_used: 1 });
        let lanes = pool.lock().unwrap().lane_views(now_secs());
        assert_eq!(lanes.len(), 4);
        for lane in lanes {
            if lane.account_id == seller {
                assert_eq!(lane.status, "paused");
                assert_eq!(lane.paused_reason.as_deref(), Some("tos_violation"));
                assert_eq!(lane.last_error, "403 reason=tos_violation");
                assert!(lane.requires_user);
                assert_eq!(lane.resume_at, 0);
            } else {
                assert_eq!(lane.status, "selling");
            }
        }
        drop(tokens);
        writer.await.unwrap();
        let rows = store.list_lane_pauses().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((&*rows[0].0, &*rows[0].1, &*rows[0].2, &*rows[0].3), (provider, seller, "", "tos_violation"));

        save_antigravity_listing(&store, seller, &asale_client_core::antigravity::Account {
            project: "test-project".into(), models: vec![next.into()], ..Default::default()
        }).await.unwrap();
        let restarted = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        rebuild_pool(&store, &restarted).await;
        let mut restarted = restarted.lock().unwrap();
        let lane = restarted.lane_views(now_secs()).into_iter().find(|l| l.model == next).unwrap();
        assert_eq!(lane.last_error, "403 reason=tos_violation");
        assert!(restarted.pick_for_sale(provider, next, None, now_secs()).is_none());
        assert_eq!(restarted.pick_for_sale(provider, flash, None, now_secs()).unwrap().account_id, "other");
    }

    #[test]
    fn a_custom_endpoint_sells_the_catalog_narrowed_to_what_it_serves() {
        // The endpoint's own list is usually far wider than the catalog — it is
        // an aggregator's whole menu — and the platform can only trade models it
        // prices. The intersection is the lane set, in both directions:
        let endpoint = ["gpt-5.5".to_string(), "claude-opus-5".to_string(), "some-model".to_string()];
        let mut sold = sellable_models(&catalog(), CUSTOM_PROVIDER, Some(&endpoint));
        sold.sort();
        assert_eq!(sold, vec!["claude-opus-5".to_string(), "gpt-5.5".to_string()]);
        // `some-model` is not traded here, and `gpt-5.4` is traded but not
        // served by this endpoint; neither may be advertised.
        assert!(!sold.contains(&"some-model".to_string()));
        assert!(!sold.contains(&"gpt-5.4".to_string()));
    }

    #[test]
    fn a_chat_only_endpoint_does_not_offer_the_responses_only_models() {
        let served = ["gpt-5.5", "gpt-5.6-luna", "claude-opus-5"].map(String::from).to_vec();
        // No `/responses` on this host: luna is listed by the aggregator and
        // still unsellable, because every tool-carrying request 400s.
        assert_eq!(
            offerable(served.clone(), true),
            vec!["gpt-5.5".to_string(), "claude-opus-5".to_string()]
        );
        // With the route it is sold like anything else, on that route.
        assert_eq!(offerable(served.clone(), false), served);
    }

    #[test]
    fn a_custom_endpoint_that_serves_nothing_advertises_nothing() {
        // Same contract as Codex's entitlement: an empty answer is a real one,
        // and a lane the upstream will refuse costs a buyer a turn and this
        // device its reputation.
        assert!(sellable_models(&catalog(), CUSTOM_PROVIDER, Some(&[])).is_empty());
        // Nothing pulled yet: a custom endpoint has no built-in fallback set,
        // because its models are its operator's, not a vendor's.
        assert!(sellable_models(&None, CUSTOM_PROVIDER, Some(&["gpt-5.5".to_string()])).is_empty());
    }

    /// Two rules meet on a Model Studio key, and both have to hold.
    ///
    /// OpenRouter prices 50 `qwen/*` ids; DashScope answers to 30 of them. The
    /// gap is not cosmetic — `qwen-2.5-72b-instruct` (Alibaba writes it without
    /// the hyphen) and the whole `qwen3-vl-*` family are third-party re-hosts
    /// Alibaba has never served — and a lane behind one of them 404s on its
    /// first request. The vendor's own `/models` is what narrows the catalog
    /// down, and it reaches this function as `entitled`.
    ///
    /// The other way round, one key there serves far more than Alibaba's own
    /// models. Filing the account under `qwen/*` — the vendor its *credential*
    /// belongs to — hid every model it resells, which is capacity the platform
    /// prices and nobody was selling.
    #[test]
    fn a_qwen_key_sells_every_vendor_alibaba_serves_and_nothing_it_does_not() {
        let mut by_provider = std::collections::BTreeMap::new();
        by_provider.insert(
            "qwen".to_string(),
            ["qwen3-max", "qwen3-vl-8b-instruct", "qwen3.8-max"].iter().map(|s| s.to_string()).collect(),
        );
        by_provider.insert("deepseek".to_string(), vec!["deepseek-v3.2".to_string()]);
        let catalog = Some(SellableCatalog { fetched_at: 1, by_provider, ..Default::default() });
        // What `/compatible-mode/v1/models` answers, trimmed to the point: it
        // is wider than this vendor's own rows, because DashScope resells other
        // vendors' models too.
        let served = ["qwen3-max".to_string(), "qwen3.8-max".to_string(), "deepseek-v3.2".to_string()];
        let mut sold = sellable_models(&catalog, Provider::Qwen.as_str(), Some(&served));
        sold.sort();
        assert_eq!(
            sold,
            vec!["deepseek-v3.2".to_string(), "qwen3-max".to_string(), "qwen3.8-max".to_string()],
            "a model the key serves sells, whichever vendor made it"
        );
        // Priced here, never served there: advertising it would cost a buyer a
        // turn and this device its reputation.
        assert!(!sold.contains(&"qwen3-vl-8b-instruct".to_string()));
        // And an id the platform does not price at all stays out, however
        // willingly the endpoint would serve it.
        let unpriced = ["moonshot-v1-8k".to_string()];
        assert!(sellable_models(&catalog, Provider::Qwen.as_str(), Some(&unpriced)).is_empty());
    }

    /// What the platform prices, in the catalog's own spelling.
    fn tradable() -> Vec<String> {
        ["claude-haiku-4-5", "claude-opus-4-5", "gpt-5.5", "gpt-5.2", "grok-4.5"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    #[test]
    fn an_unprefixed_dotted_anthropic_id_still_finds_its_catalog_row() {
        // The b.ai shape: no vendor prefix, and Anthropic's published dotted
        // version. Guessing the vendor from the id cannot work here — there is
        // nothing to guess from — so the catalog decides, and a whole family
        // stops being invisible.
        let ids: Vec<String> =
            ["claude-opus-4.5", "gpt-5.2"].iter().map(|s| s.to_string()).collect();
        let idx = index_custom_models(&ids, &tradable());
        assert_eq!(idx.get("claude-opus-4-5").map(String::as_str), Some("claude-opus-4.5"));
        // An id the vendor already publishes dotted is left alone — OpenAI's
        // real API id *is* `gpt-5.2`.
        assert_eq!(idx.get("gpt-5.2").map(String::as_str), Some("gpt-5.2"));
    }

    /// Model Studio resells other vendors' models under the reseller's own
    /// casing. The catalog — like every vendor's own API — spells them lower,
    /// so without folding the case the newest GLM and MiniMax flagships matched
    /// nothing and were quietly unsellable on a key that serves them.
    #[test]
    fn a_resellers_capitalised_id_finds_its_lowercase_catalog_row() {
        let ids: Vec<String> = ["ZHIPU/GLM-5.3", "MiniMax/MiniMax-M3", "MiniMax-M2.5"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let catalog: Vec<String> =
            ["glm-5.3", "minimax-m3", "minimax-m2.5"].iter().map(|s| s.to_string()).collect();
        let idx = index_custom_models(&ids, &catalog);
        assert_eq!(idx.get("glm-5.3").map(String::as_str), Some("ZHIPU/GLM-5.3"));
        assert_eq!(idx.get("minimax-m3").map(String::as_str), Some("MiniMax/MiniMax-M3"));
        assert_eq!(idx.get("minimax-m2.5").map(String::as_str), Some("MiniMax-M2.5"));
        // The request still goes out under the endpoint's own spelling — only
        // the market id is folded.
        assert!(idx.values().all(|v| v.contains(char::is_uppercase)));
    }

    /// GitHub asale-ai/asale#3, with the account's and the catalog's real lists.
    /// Exact matching found 2 lanes, both at 5% of list; the effort-suffixed
    /// flagship the market prices at 100% was invisible.
    #[test]
    fn antigravitys_effort_suffixed_ids_find_their_market_rows() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let upstream = s(&[
            "chat_20706", "chat_23310", "claude-opus-4-6-thinking", "claude-sonnet-4-6",
            "gemini-2.5-flash", "gemini-2.5-flash-lite", "gemini-2.5-flash-thinking", "gemini-2.5-pro",
            "gemini-3-flash", "gemini-3.1-flash-image", "gemini-3.1-flash-lite", "gemini-3.5-flash-lite",
            "gemini-3.8-flash-high", "gemini-3.8-flash-low", "gemini-3.8-flash-medium",
            "gemini-3.8-flash-tiered", "gemini-4-argon-disabled", "gpt-oss-120b-medium",
            "tab_flash_lite_preview", "tab_jump_flash_lite_preview",
        ]);
        let catalog = s(&[
            "claude-fable-5", "claude-haiku-4-5", "claude-opus-5", "claude-sonnet-5",
            "gemini-3-flash-preview", "gemini-3.1-flash-lite", "gemini-3.1-flash-lite-preview",
            "gemini-3.1-pro-preview", "gemini-3.5-flash-lite", "gemini-3.7-flash", "gemini-3.8-flash",
            "gemini-4-argon", "gemma-3-27b-it",
        ]);
        let idx = index_custom_models(&upstream, &catalog);
        let got: Vec<(&str, &str)> = idx.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            got,
            vec![
                ("gemini-3-flash-preview", "gemini-3-flash"),
                ("gemini-3.1-flash-lite", "gemini-3.1-flash-lite"),
                ("gemini-3.5-flash-lite", "gemini-3.5-flash-lite"),
                // Deterministic winner among the four variants, whatever their order.
                ("gemini-3.8-flash", "gemini-3.8-flash-high"),
            ]
        );
        // A disabled id is never mapped onto the live market id.
        assert!(!idx.contains_key("gemini-4-argon"));
        let mut reversed = upstream.clone();
        reversed.reverse();
        assert_eq!(index_custom_models(&reversed, &catalog), idx);
        // The literal match outranks the `-preview` guess: `gemini-3.1-flash-lite`
        // must not also claim `gemini-3.1-flash-lite-preview` ahead of itself.
        assert!(!idx.contains_key("gemini-3.1-flash-lite-preview"));
        // Stripping only ever proposes; the catalog still decides. `gpt-oss-120b`
        // is not priced, so its `-medium` variant stays out, and is logged.
        assert!(unmatched_ids(&upstream, &idx).contains(&"gpt-oss-120b-medium"));
        assert!(unmatched_ids(&upstream, &idx).contains(&"gemini-4-argon-disabled"));
    }

    #[test]
    fn a_literal_listing_beats_an_effort_variant() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let idx = index_custom_models(&s(&["gemini-3.8-flash-high", "gemini-3.8-flash"]), &s(&["gemini-3.8-flash"]));
        assert_eq!(idx.get("gemini-3.8-flash").map(String::as_str), Some("gemini-3.8-flash"));
    }

    #[test]
    fn a_model_the_platform_does_not_price_is_left_out() {
        let ids: Vec<String> = ["meta/llama-4", "some-local-model"].iter().map(|s| s.to_string()).collect();
        assert!(index_custom_models(&ids, &tradable()).is_empty());
    }

    #[test]
    fn before_the_first_catalog_pull_the_best_guess_is_kept() {
        // Dropping everything would leave an endpoint connected a minute ago
        // advertising nothing until the next hourly refresh; `sellable_models`
        // intersects with the catalog again anyway, so a wrong guess is free.
        let ids = vec!["anthropic/claude-haiku-4.5".to_string()];
        let idx = index_custom_models(&ids, &[]);
        assert_eq!(idx.get("claude-haiku-4-5").map(String::as_str), Some("anthropic/claude-haiku-4.5"));
    }

    #[test]
    fn an_aggregators_ids_are_indexed_under_the_names_the_market_trades() {
        // The case that decides whether this feature works at all: an
        // aggregator lists vendor-prefixed, dotted ids, and the catalog trades
        // the bare hyphenated ones. Without the mapping the intersection is
        // empty and the endpoint sells nothing.
        let ids: Vec<String> = ["anthropic/claude-haiku-4.5", "openai/gpt-5.5", "x-ai/grok-4.5"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let catalog: Vec<String> =
            ["claude-haiku-4-5", "gpt-5.5", "grok-4.5"].iter().map(|s| s.to_string()).collect();
        let idx = index_custom_models(&ids, &catalog);
        // Anthropic is the one vendor whose published id is not its API id.
        assert_eq!(idx.get("claude-haiku-4-5").map(String::as_str), Some("anthropic/claude-haiku-4.5"));
        // Everyone else publishes the dotted name as the real id, so only the
        // vendor prefix comes off.
        assert_eq!(idx.get("gpt-5.5").map(String::as_str), Some("openai/gpt-5.5"));
        assert_eq!(idx.get("grok-4.5").map(String::as_str), Some("x-ai/grok-4.5"));
    }

    #[test]
    fn the_directly_hosted_id_beats_the_resellers_spelling() {
        // Model Studio lists the models it resells under both spellings, and
        // only the bare one answers without a separate subscription. Taken from
        // its live `/models`, with the catalog ids the platform trades.
        let ids: Vec<String> = ["ZHIPU/GLM-5.2", "glm-5.2", "MiniMax/MiniMax-M3", "xiaomi/mimo-v2.5-pro"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let catalog: Vec<String> =
            ["glm-5.2", "minimax-m3", "mimo-v2.5-pro"].iter().map(|s| s.to_string()).collect();
        let idx = index_custom_models(&ids, &catalog);
        assert_eq!(idx.get("glm-5.2").map(String::as_str), Some("glm-5.2"));
        // The other two are listed only as marketplace entries, so the prefixed
        // id is the only one there is — and it still maps to its market row.
        assert_eq!(idx.get("minimax-m3").map(String::as_str), Some("MiniMax/MiniMax-M3"));
        assert_eq!(idx.get("mimo-v2.5-pro").map(String::as_str), Some("xiaomi/mimo-v2.5-pro"));
    }

    #[test]
    fn an_unprefixed_id_is_already_a_market_id() {
        // A vendor's own API — and most self-hosted gateways — list models
        // without a vendor prefix, and those ids need no translation at all.
        let idx = index_custom_models(
            &["claude-opus-5".to_string(), "gpt-5.5".to_string()],
            &["claude-opus-5".to_string(), "gpt-5.5".to_string()],
        );
        assert_eq!(idx.get("claude-opus-5").map(String::as_str), Some("claude-opus-5"));
        assert_eq!(idx.len(), 2);
    }

    #[test]
    fn a_subscription_is_unaffected_by_the_custom_arm() {
        // The catalog column still decides for every ordinary provider, and a
        // custom endpoint's presence does not widen it.
        assert_eq!(sellable_models(&catalog(), "claude", None), vec!["claude-opus-5".to_string()]);
    }

    #[test]
    fn only_the_vendors_a_subscription_can_serve_are_mapped() {
        // Every vendor also maps to the aggregator, which resells all of them
        // — see `providers::resells_other_vendors`. What follows is the
        // vendor's *own* families, in the order the Sell page offers them.
        let own = |vendor: &str| -> Vec<Provider> {
            providers_for_vendor(vendor)
                .iter()
                .copied()
                .filter(|p| *p != Provider::Openrouter)
                .collect()
        };
        assert_eq!(own("anthropic"), [Provider::Claude, Provider::ClaudeWork, Provider::ClaudeExtra, Provider::Antigravity]);
        assert_eq!(own("openai"), [Provider::Codex]);
        assert_eq!(own("google"), [Provider::Gemini, Provider::Antigravity]);
        // Both flavours of a vendor serve its catalog rows — the subscription
        // and the metered platform key differ only in which host they reach.
        assert_eq!(own("moonshotai"), [Provider::Kimi, Provider::KimiApi]);
        assert_eq!(own("qwen"), [Provider::Qwen]);
        // The catalog spells this one with a hyphen; `xai` is not the slug.
        assert_eq!(own("x-ai"), [Provider::Xai, Provider::XaiApi]);
        // DeepSeek's slug and its credential family are the same word — the
        // company ships no subscription for a metered key to be told apart from.
        assert_eq!(own("deepseek"), [Provider::Deepseek]);
        for vendor in ["anthropic", "openai", "google", "moonshotai", "qwen", "x-ai", "deepseek"] {
            assert!(
                providers_for_vendor(vendor).contains(&Provider::Openrouter),
                "an aggregator key serves `{vendor}` too"
            );
        }
        assert!(providers_for_vendor("xai").is_empty());
        // OpenRouter routing aliases are not ids any vendor API accepts.
        assert!(providers_for_vendor("~anthropic").is_empty());
        assert!(providers_for_vendor("nope").is_empty());
        // A vendor nobody sells a subscription to is the aggregator's alone —
        // `meta-llama` and the other chat vendors only OpenRouter serves used
        // to land here, in the empty case, which meant a seller with an
        // aggregator key never advertised a row of theirs.
        for vendor in ["meta-llama", "tencent", "perplexity", "recraft"] {
            assert_eq!(providers_for_vendor(vendor), [Provider::Openrouter]);
        }
    }

    /// Every provider the Sell page can connect must resolve to an adapter, or
    /// its accounts sit in the list doing nothing: `refresh_due_tokens` skips
    /// what it cannot build, and so does anything else keyed on the adapter.
    #[test]
    fn every_connectable_provider_has_an_adapter() {
        for p in asale_protocol::ids::subscribable_providers().into_iter().filter(|p| *p != Provider::Gemini) {
            let a = adapter_for(p.as_str())
                .unwrap_or_else(|| panic!("`{p}` can be connected but has no adapter"));
            assert_eq!(a.provider(), p);
        }
        assert!(adapter_for("gemini").is_none());
        assert!(adapter_for("nope").is_none());
    }

    /// The reading of [`providers_for_modality`] the assertions below want:
    /// "may this credential family advertise a row of this modality".
    fn can_serve_modality(provider: &str, m: Modality) -> bool {
        match providers_for_modality(m) {
            None => true,
            Some(allowed) => Provider::from_str_opt(provider).is_some_and(|p| allowed.contains(&p)),
        }
    }

    #[test]
    fn a_chat_subscription_never_advertises_a_model_it_has_no_endpoint_for() {
        // Text is everyone's to sell — a subscription, a pasted key, a custom
        // endpoint, the aggregator.
        for p in ["claude", "codex", "custom", "openrouter"] {
            assert!(can_serve_modality(p, Modality::Text), "`{p}` must still sell chat");
        }
        // Everything else is the aggregator's alone. Offering a Codex bearer a
        // text-to-video model buys a 404 and costs that seller the failure.
        for m in [Modality::Image, Modality::Video, Modality::Speech, Modality::Transcription] {
            assert!(can_serve_modality("openrouter", m), "the aggregator serves `{m}`");
            for p in ["claude", "codex", "gemini", "custom", "qwen"] {
                assert!(!can_serve_modality(p, m), "`{p}` has no `{m}` endpoint");
            }
        }
        // A provider string nothing answers to sells nothing but text, which is
        // the same answer an older build would have given.
        assert!(can_serve_modality("nope", Modality::Text));
        assert!(!can_serve_modality("nope", Modality::Image));
    }

    /// The one non-text modality an ordinary vendor key serves, and the list
    /// that says which — held to the protocol's own answer, which is what the
    /// gateway denies buyers on. Two lists that drifted would put a lane on the
    /// market that every buy refuses.
    #[test]
    fn a_vector_is_sold_by_every_family_with_the_route() {
        for p in Provider::ALL {
            assert_eq!(
                can_serve_modality(p.as_str(), Modality::Embeddings),
                asale_protocol::providers::serves_embeddings(p),
                "`{p}` disagrees with the protocol about `/embeddings`"
            );
        }
    }

    #[test]
    fn a_catalog_row_is_read_from_the_column_the_gateway_routes_on() {
        // `output_modalities` wins where the server sent it.
        assert_eq!(
            row_modality(&json!({"modality": "text->text", "output_modalities": ["video"]})),
            Modality::Video
        );
        // And the `modality` string is the fallback for a server that predates
        // the column.
        assert_eq!(row_modality(&json!({"modality": "text->image"})), Modality::Image);
        // Neither one present is text, never "unroutable": a sparse row must
        // not silently remove capacity that has been selling all along.
        assert_eq!(row_modality(&json!({})), Modality::Text);
        assert_eq!(row_modality(&json!({"output_modalities": []})), Modality::Text);
    }

    /// A cached catalog is the answer even when it lists nothing for this
    /// provider — falling back to the built-in list there would put capacity
    /// back on the market that the platform refuses to relay.
    #[test]
    fn the_built_in_list_is_only_used_before_the_first_pull() {
        let none = None;
        assert_eq!(
            sellable_models(&none, "claude", None),
            vec!["claude-opus-5", "claude-sonnet-5", "claude-haiku-4-5"]
        );

        let mut by_provider = std::collections::BTreeMap::new();
        by_provider.insert("claude".to_string(), vec!["claude-sonnet-5".to_string()]);
        let pulled = Some(SellableCatalog { fetched_at: 1, by_provider, ..Default::default() });
        assert_eq!(sellable_models(&pulled, "claude", None), vec!["claude-sonnet-5"]);
        assert!(sellable_models(&pulled, "gemini", None).is_empty(), "the catalog's silence is an answer");
    }

    /// The ChatGPT backend that serves a Codex subscription is entitled to a
    /// slice of the platform's models and answers every other slug with
    /// `400 … "is not supported when using Codex with a ChatGPT account"` —
    /// after the request has been matched, preauthorized and routed. So the
    /// catalog is filtered by what the account itself says it may use.
    #[test]
    fn codex_only_advertises_what_the_chatgpt_account_is_entitled_to() {
        let mut by_provider = std::collections::BTreeMap::new();
        by_provider.insert(
            "codex".to_string(),
            vec![
                "gpt-5.1".to_string(),      // platform-only: refused upstream
                "gpt-5-codex".to_string(),  // ditto, despite the name
                "gpt-6-astra".to_string(), // already granted by the older probe
                "gpt-6.1-sol".to_string(),
                "gpt-6.2-sol".to_string(),
            ],
        );
        let pulled = Some(SellableCatalog { fetched_at: 1, by_provider, ..Default::default() });
        let older = ["gpt-6-astra".into()];
        assert_eq!(sellable_models(&pulled, "codex", Some(&older)), vec!["gpt-6-astra"]);

        // The current probe adds the two priced Sol models. GPT-6 Sol still
        // needs a market catalog row even when the upstream returns it.
        let granted = ["gpt-6-astra", "gpt-6.1-sol", "gpt-6.2-sol", "gpt-6-sol"].map(String::from);
        assert_eq!(
            sellable_models(&pulled, "codex", Some(&granted)),
            vec!["gpt-6-astra", "gpt-6.1-sol", "gpt-6.2-sol"],
            "the catalog and the grant have to agree"
        );

        // Nothing granted (or nothing ever discovered) means nothing advertised:
        // a lane that can only fail is worse than no lane.
        assert!(sellable_models(&pulled, "codex", Some(&[])).is_empty());
    }

    /// OpenRouter and xAI do not spell every Grok id the same way, and an id
    /// the vendor has never heard of fails *after* the request was matched,
    /// preauthorized and routed — so the publisher wears a failure it did not
    /// cause. Those rows are dropped rather than guessed at.
    #[test]
    fn grok_ids_the_vendor_api_would_reject_are_not_advertised() {
        let mut by_provider = std::collections::BTreeMap::new();
        by_provider.insert(
            "xai".to_string(),
            vec![
                "grok-4.5".to_string(),
                "grok-4.3".to_string(),
                // OpenRouter's spelling; xAI serves `grok-4.20-0309-reasoning`
                // and `-non-reasoning`, and picking one would be a guess.
                "grok-4.20".to_string(),
                "grok-4.20-multi-agent".to_string(),
            ],
        );
        let pulled = Some(SellableCatalog { fetched_at: 1, by_provider, ..Default::default() });
        assert_eq!(sellable_models(&pulled, "xai", None), vec!["grok-4.5", "grok-4.3"]);

        // Moonshot's ids line up with the catalog, so nothing is filtered.
        assert!(native_models("kimi").is_none());
        let mut by_provider = std::collections::BTreeMap::new();
        by_provider.insert("kimi".to_string(), vec!["kimi-k2.7-code".to_string()]);
        let pulled = Some(SellableCatalog { fetched_at: 1, by_provider, ..Default::default() });
        assert_eq!(sellable_models(&pulled, "kimi", None), vec!["kimi-k2.7-code"]);
    }

    /// DeepSeek answers to two model strings and the catalog lists ten under
    /// its slug: the dated re-posts its own pointers resolve to, and the V3/R1
    /// back catalogue an aggregator can still route. A key that advertised
    /// those would be matched and then refused by its own vendor.
    #[test]
    fn deepseek_advertises_only_the_two_ids_its_api_accepts() {
        let mut by_provider = std::collections::BTreeMap::new();
        by_provider.insert(
            "deepseek".to_string(),
            vec![
                "deepseek-v4-flash".to_string(),
                // What `deepseek-v4-flash` currently resolves to — a real
                // catalog row, and not a string the vendor takes.
                "deepseek-v4-flash-0731".to_string(),
                "deepseek-v4-pro".to_string(),
                "deepseek-v3.2".to_string(),
            ],
        );
        let pulled = Some(SellableCatalog { fetched_at: 1, by_provider, ..Default::default() });
        assert_eq!(
            sellable_models(&pulled, "deepseek", None),
            vec!["deepseek-v4-flash", "deepseek-v4-pro"]
        );
    }

    /// The offline fallback has to satisfy the same rule as the catalog: it is
    /// advertised before anything has been pulled, so a stale id there puts
    /// unusable capacity on the market for as long as the device is offline.
    #[test]
    fn the_built_in_lists_only_name_ids_the_vendor_serves() {
        for provider in ["xai", "xai_api", "deepseek"] {
            let native = native_models(provider).unwrap();
            for m in fallback_models(provider) {
                assert!(native.contains(m), "`{m}` is not an id the {provider} API serves");
            }
        }
        assert!(!fallback_models("kimi").is_empty(), "a fresh Kimi install must have something to sell");
    }

    // ── The sell gate ───────────────────────────────────────────────────────

    #[test]
    fn codex_empty_entitlements_expire_before_nonempty_ones() {
        let version = asale_client_core::discovery::CODEX_CLIENT_VERSION;
        let mut entry = CodexEntitlement {
            fetched_at: 100,
            models: vec![],
            plan: Some("prolite".into()),
            client_version: version.into(),
        };
        let retry_at = entry.fetched_at + CODEX_ENTITLEMENT_RETRY_BACKOFF;
        assert!(entry.is_fresh(retry_at - 1, Some("prolite"), version));
        assert!(!entry.is_fresh(retry_at, Some("prolite"), version));
        entry.models.push("gpt-test".into());
        assert!(entry.is_fresh(retry_at, Some("prolite"), version));
        assert!(!entry.is_fresh(retry_at, Some("free"), version));
    }

    /// Recent caches from an earlier probe version must be refreshed off the
    /// request path, including legacy records without a recorded version.
    #[tokio::test]
    async fn codex_version_changes_refresh_a_recent_entitlement_without_blocking() {
        let s = asale_client_core::store::LocalStore::open_memory().await.unwrap();
        s.upsert_tool("codex", "a@b.io", "asale:codex:a@b.io", &["import"], "import").await.unwrap();
        let tool = s.list_tools().await.unwrap().into_iter().next().unwrap();
        let key = codex_entitlement_key(&tool.account_id);
        let retry_key = codex_entitlement_retry_key(&tool.account_id);
        let mut old = json!({"fetched_at": now_secs(), "models": ["gpt-6-astra"]});
        for version in [None, Some("0.153.4")] {
            if let Some(version) = version {
                old["client_version"] = json!(version);
            }
            s.set_setting(&key, &old.to_string()).await.unwrap();
            s.set_setting(&retry_key, "0").await.unwrap();

            let models = tokio::time::timeout(Duration::from_secs(1), codex_entitlement(&s, &tool)).await.unwrap();
            assert_eq!(models, vec!["gpt-6-astra"]);
            // No secret for this test account. A queued probe leaves its
            // backoff marker and the last good list in place.
            let marker = s.get_setting(&retry_key).await.unwrap().unwrap();
            assert!(marker.parse::<i64>().unwrap() > 0);
        }
    }


    use asale_client_core::store::LocalStore;

    /// A store holding one sell-enabled Claude account that has served
    /// `sold` tokens, with `claude-opus-5` and `claude-sonnet-5` tradable.
    async fn gated_store(sold: i64) -> LocalStore {
        // These declare Claude subscription lanes, which are withheld without
        // the fingerprint module; the module itself is tested in asale-cloak.
        asale_client_core::cloak::assume_available_for_tests();
        let s = LocalStore::open_memory().await.unwrap();
        s.upsert_tool("claude", "a@b.io", "asale:claude:a@b.io", &["oauth"], "oauth").await.unwrap();
        s.set_tool_sell("claude", "a@b.io", true, 0).await.unwrap();
        let mut by_provider = std::collections::BTreeMap::new();
        by_provider.insert(
            "claude".to_string(),
            vec!["claude-opus-5".to_string(), "claude-sonnet-5".to_string()],
        );
        let cat = SellableCatalog { fetched_at: now_secs(), by_provider, ..Default::default() };
        s.set_setting(CATALOG_KEY, &serde_json::to_string(&cat).unwrap()).await.unwrap();
        s.insert_provider_record("t1", "claude", "a@b.io", "claude-opus-5", sold, 0, 0, 0, "ok")
            .await
            .unwrap();
        s
    }

    /// Bank a reading the way `commands::usage` does.
    async fn bank(s: &LocalStore, at: i64, windows: serde_json::Value) {
        let snap = serde_json::json!({ "at": at, "windows": windows });
        s.set_setting("quota_snapshot:claude:a@b.io", &snap.to_string()).await.unwrap();
    }

    fn quota_of(pool: &StdMutex<AccountPool>) -> u64 {
        pool.lock().unwrap().lane_views(now_secs())[0].quota_remaining
    }

    fn status_of(pool: &StdMutex<AccountPool>) -> String {
        pool.lock().unwrap().statuses(now_secs())[0].status.clone()
    }

    /// The production failure this whole path was rebuilt for: a device that has
    /// sold far past every guessed plan cap — with no reading banked at all —
    /// keeps selling, because nothing local is entitled to that verdict.
    ///
    /// Before, `plan_window_cap` (220k for a Claude login, which never carries a
    /// plan) minus local sales declared the subscription spent. In production
    /// that pulled all six Claude lanes of the only seller of `claude-opus-5`
    /// off the market for a minute and a half at a time, several times a day,
    /// while Anthropic's own utilisation reading did not move at all.
    #[tokio::test]
    async fn selling_past_every_guessed_cap_no_longer_stops_the_account() {
        let store = gated_store(50_000_000).await;
        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "available", "50M sold against a 220k guess, still selling");
        assert_eq!(quota_of(&pool), asale_client_core::pool::UNCAPPED);
    }

    /// A reading that says the account has room changes nothing either — it is
    /// not converted into a token headroom that local sales can eat through.
    #[tokio::test]
    async fn a_reading_with_headroom_is_never_turned_back_into_a_token_budget() {
        let store = gated_store(50_000_000).await;
        let now = now_secs();
        bank(
            &store,
            now,
            serde_json::json!([
                {"key":"5h","used_percent":3.0,"reset_at":now + 9_000,"window_seconds":18_000},
                {"key":"7d","used_percent":77.0,"reset_at":now + 200_000,"window_seconds":604_800},
            ]),
        )
        .await;
        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "available");
        // 23% of a guessed 4.4M would have been ~1M tokens, and this device has
        // sold fifty times that since the reading. That subtraction is what used
        // to empty the market; it no longer exists.
        assert_eq!(quota_of(&pool), asale_client_core::pool::UNCAPPED);
    }

    #[tokio::test]
    async fn sell_window_limit_pauses_new_sales_at_or_above_threshold_until_reset() {
        let store = gated_store(1_000).await;
        let now = now_secs();
        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        let windows = |pct| serde_json::json!([
            {"key":"5h","used_percent":pct,"reset_at":now + 300},
            {"key":"7d","used_percent":20.0,"reset_at":now + 3_600},
        ]);

        // Existing accounts are unlimited and can still sell at 99%.
        assert_eq!(store.list_tools().await.unwrap()[0].sell_window_limit, 0);
        bank(&store, now, windows(99.0)).await;
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "available");

        store.set_tool_sell_window_limit("claude", "a@b.io", 85).await.unwrap();
        for (pct, status) in [(84.99, "available"), (85.0, "exhausted"), (85.01, "exhausted")] {
            bank(&store, now, windows(pct)).await;
            rebuild_pool(&store, &pool).await;
            assert_eq!(status_of(&pool), status);
        }
        {
            let mut pool = pool.lock().unwrap();
            assert_eq!(pool.next_auto_resume(now), Some(now + 300));
            assert!(pool.pick_for_sale("claude", "claude-opus-5", None, now).is_none());
            assert!(pool.pick("claude", now).is_some(), "local use remains available");
        }

        bank(&store, now, serde_json::json!([
            {"key":"5h","used_percent":85.01,"reset_at":now - 1},
            {"key":"7d","used_percent":20.0,"reset_at":now + 3_600},
        ])).await;
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "available");

        // The window rolling over must not clear an independent daily stop.
        store.set_tool_sell("claude", "a@b.io", true, 1_000).await.unwrap();
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "exhausted");
        assert_eq!(store.list_tools().await.unwrap()[0].sell_window_limit, 85);
    }

    /// The operator's daily cap stops the whole account until UTC rollover.
    #[tokio::test]
    async fn the_operators_own_daily_cap_still_stops_the_account() {
        let store = gated_store(500_000).await;
        store.set_tool_sell("claude", "a@b.io", true, 400_000).await.unwrap();
        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "exhausted");
        assert_eq!(quota_of(&pool), 0);
        let back = pool.lock().unwrap().next_auto_resume(now_secs());
        assert_eq!(back, Some(crate::commands::day_start_ts() + 86_400));
    }

    /// The vendor's *own* verdict still stops the sale: a window it reports as
    /// fully spent is not an estimate, and selling into it only burns buyer
    /// requests on 429s we were told about in advance. It carries the instant it
    /// comes back, too.
    #[tokio::test]
    async fn a_window_the_vendor_reports_as_spent_stops_selling_and_says_when_it_returns() {
        let store = gated_store(1_000).await;
        let now = now_secs();
        bank(
            &store,
            now,
            serde_json::json!([{"key":"5h","used_percent":100.0,"reset_at":now + 3_600,"window_seconds":18_000}]),
        )
        .await;
        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "exhausted");
        // And the daemon wakes for it rather than waiting out the next rebuild.
        assert_eq!(pool.lock().unwrap().next_auto_resume(now), Some(now + 3_600));
    }

    /// Opus's own weekly window is spent; Sonnet's is not. One lane leaves the
    /// market, the other keeps selling — which is the whole reason scoped
    /// windows are kept apart from the account-wide ones.
    #[tokio::test]
    async fn a_spent_opus_window_leaves_the_rest_of_the_subscription_selling() {
        let store = gated_store(1_000).await;
        let now = now_secs();
        bank(
            &store,
            now,
            serde_json::json!([
                {"key":"5h","used_percent":10.0,"reset_at":now + 9_000,"window_seconds":18_000},
                {"key":"7d_opus","used_percent":100.0,"reset_at":now + 50_000,"window_seconds":604_800},
            ]),
        )
        .await;
        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "partial", "only the Opus window is spent");
        let views = pool.lock().unwrap().lane_views(now);
        let lane = |m: &str| views.iter().find(|v| v.model == m).unwrap().clone();
        assert_eq!(lane("claude-opus-5").status, "paused");
        assert_eq!(lane("claude-opus-5").paused_reason.as_deref(), Some("quota"));
        assert_eq!(lane("claude-opus-5").resume_at, now + 50_000);
        assert_eq!(lane("claude-sonnet-5").status, "selling");
    }

    #[tokio::test]
    async fn antigravity_rate_limit_withdraws_only_the_failed_model_from_supply() {
        let store = LocalStore::open_memory().await.unwrap();
        let provider = "antigravity";
        let opus = "claude-opus-5-5";
        let flash = "gemini-3-flash-preview";
        let mut account = AccountRuntime::new(provider, "test", "ref").with_models([opus, flash]);
        account.sell_enabled = true;
        let pool = Arc::new(StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst)));
        pool.lock().unwrap().set_accounts(vec![account]);
        let tokens = PoolTokens { pool: pool.clone(), lanes: None, store: None };
        let reset_at = now_secs() + 120;
        tokens.report(provider, "test", opus, TaskOutcome::RateLimited { reset_at: Some(reset_at) });

        let items = build_supply_items(&store, &pool).await;
        let offer = |model: &str| items.as_array().unwrap().iter().find(|item| item["model"] == model).unwrap();
        assert_eq!(offer(opus)["available"], false);
        assert_eq!(offer(opus)["paused_reason"], "rate_limit");
        assert_eq!(offer(opus)["resume_at"], reset_at);
        assert_eq!(offer(flash)["available"], true);
    }

    #[tokio::test]
    async fn antigravity_model_windows_gate_supply_using_the_routed_model() {
        let store = LocalStore::open_memory().await.unwrap();
        let provider = "antigravity";
        let account = "test@example.com";
        let opus = "claude-opus-5-5";
        let flash = "gemini-3-flash-preview";
        let now = now_secs();
        let reset = now + 300;
        store.upsert_tool(provider, account, "test", &["oauth"], "oauth").await.unwrap();
        store.set_tool_sell(provider, account, true, 0).await.unwrap();
        store.set_tool_concurrency(provider, account, 1).await.unwrap();
        store.set_tool_sell_window_limit(provider, account, 80).await.unwrap();
        let catalog = SellableCatalog {
            fetched_at: now,
            by_provider: [(provider.into(), vec![opus.into(), flash.into()])].into(),
            ..Default::default()
        };
        store.set_setting(CATALOG_KEY, &serde_json::to_string(&catalog).unwrap()).await.unwrap();
        save_antigravity_listing(&store, account, &asale_client_core::antigravity::Account {
            project: "test-project".into(),
            models: vec!["claude-opus-5-5-high".into(), "gemini-3-flash".into()],
            ..Default::default()
        }).await.unwrap();

        let windows = |opus_used, opus_reset| json!([
            {"key":"ws_claude-opus-5-5-high", "used_percent":opus_used, "reset_at":opus_reset},
            {"key":"ws_claude-opus-5-5-low", "used_percent":100.0, "reset_at":reset},
            {"key":"ws_gemini-3-flash", "used_percent":35.0, "reset_at":reset},
        ]);
        let quota_key = crate::commands::usage::quota_snapshot_key(provider, account);
        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        let assert_lanes = |opus_status, flash_status| {
            let views = pool.lock().unwrap().lane_views(now_secs());
            let lane = |model| views.iter().find(|v| v.model == model).expect("market model listed");
            assert_eq!(lane(opus).status, opus_status);
            assert_eq!(lane(flash).status, flash_status);
            if opus_status == "paused" {
                assert!(lane(opus).model_threshold_paused);
                assert_eq!(lane(opus).resume_at, reset);
            }
        };

        store.set_setting(&quota_key, &json!({"at":now, "windows":windows(90.0, reset)}).to_string()).await.unwrap();
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "partial");
        assert_lanes("paused", "selling");
        let items = build_supply_items(&store, &pool).await;
        let availability = |model| items.as_array().unwrap().iter().find(|x| x["model"] == model).unwrap()["available"].as_bool();
        assert_eq!(availability(opus), Some(false));
        assert_eq!(availability(flash), Some(true));
        {
            let mut pool = pool.lock().unwrap();
            assert_eq!(pool.next_auto_resume(now), Some(reset));
            assert!(pool.pick_for_sale(provider, opus, None, now).is_none());
            assert!(pool.pick_for_sale(provider, flash, None, now).is_some());
            assert!(pool.lane_saturated(provider, flash, None, now));
            assert!(!pool.lane_saturated(provider, opus, None, now));
            pool.on_success(provider, account, flash, 0);
            assert!(pool.pick_local(provider, opus, now).is_some());
            pool.on_success(provider, account, opus, 0);
            assert!(pool.pick_for_sale(provider, opus, None, now).is_none());
        }

        store.set_tool_sell_window_limit(provider, account, 95).await.unwrap();
        rebuild_pool(&store, &pool).await;
        assert_lanes("selling", "selling");
        store.set_tool_sell_window_limit(provider, account, 80).await.unwrap();
        rebuild_pool(&store, &pool).await;
        assert_lanes("paused", "selling");
        assert_eq!(pool.lock().unwrap().lane_views(reset).iter().find(|v| v.model == opus).unwrap().status, "selling");

        pool.lock().unwrap().pause_lane(provider, account, flash, PauseReason::Manual, 0);
        store.set_setting(&quota_key, &json!({"at":now, "windows":windows(75.0, reset)}).to_string()).await.unwrap();
        rebuild_pool(&store, &pool).await;
        assert_lanes("selling", "paused");
    }

    /// The account whose lanes this whole rewrite is about: a Max 20×
    /// subscription that Anthropic reports as 7% / 54% spent. It sells, and it
    /// declares a flat window rather than a number derived from a guessed cap.
    #[tokio::test]
    async fn the_production_account_that_was_selling_nothing_stays_on_the_market() {
        let store = gated_store(238_734).await;
        let now = now_secs();
        // What `quota_poll::refresh_plan` writes after reading the profile.
        store.set_setting("plan:claude:a@b.io", "max20").await.unwrap();
        bank(
            &store,
            now,
            serde_json::json!([
                {"key":"5h","used_percent":7.0,"reset_at":now + 17_000,"window_seconds":18_000},
                {"key":"7d","used_percent":54.0,"reset_at":now + 240_000,"window_seconds":604_800},
            ]),
        )
        .await;
        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "available");
        assert_eq!(quota_of(&pool), asale_client_core::pool::UNCAPPED);
        // And every lane of it is on the market, Opus included — nothing in
        // this reading is scoped to a model.
        let views = pool.lock().unwrap().lane_views(now);
        assert!(views.iter().all(|v| v.status == "selling"), "{views:?}");
        // What the market is told: a flat, finite window, the same one a metered
        // key declares. Not `guessed cap × headroom`, which is the number that
        // used to run out mid-afternoon.
        let items = build_supply_items(&store, &pool).await;
        let first = items.as_array().unwrap().first().unwrap();
        assert_eq!(first["window_remaining"].as_i64(), Some(CUSTOM_WINDOW_TOKENS as i64));
        assert_eq!(first["available"].as_bool(), Some(true));
    }

    /// A reserve above the market is an *offer*, and the market only finds it
    /// if the lane is declared. Hiding it client-side is what answered a buyer
    /// "nobody is selling this" on 2026-08-26 while endpoints stood ready at
    /// 60–90% against a 34% market: the gateway logged `withheld_ask_pct: 0`
    /// because a lane it was never told about has no ask to escalate to.
    #[tokio::test]
    async fn a_reserve_above_the_market_is_declared_as_an_ask() {
        let store = gated_store(0).await;
        store.set_tool_ratio_band("claude", "a@b.io", 90, 100).await.unwrap();
        // What the market pays: far below this seller's floor.
        let mut by_provider = std::collections::BTreeMap::new();
        by_provider.insert("claude".to_string(), vec!["claude-opus-5".to_string()]);
        let cat = SellableCatalog {
            fetched_at: now_secs(),
            by_provider,
            ratios: [("claude-opus-5".to_string(), 34)].into_iter().collect(),
            priced_at: now_secs(),
            ..Default::default()
        };
        store.set_setting(CATALOG_KEY, &serde_json::to_string(&cat).unwrap()).await.unwrap();

        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        rebuild_pool(&store, &pool).await;
        let items = build_supply_items(&store, &pool).await;
        let opus = items
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["model"] == "claude-opus-5")
            .expect("the lane is declared, not withheld");
        assert_eq!(opus["available"].as_bool(), Some(true));
        assert_eq!(opus["ask_ratio"].as_i64(), Some(90), "the reserve is the offer");
        assert!(opus["window_remaining"].as_i64().unwrap_or(0) > 0, "with capacity behind it");
    }

    #[tokio::test]
    async fn stale_claude_snapshot_keeps_confirmed_exhaustion_until_the_last_reset() {
        let store = gated_store(239_000).await;
        let now = now_secs();
        let weekly_reset = now + 90_000;
        let at = now - crate::commands::usage::GATE_SNAPSHOT_MAX_AGE - 60;
        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        bank(&store, at, json!([
            {"key":"5h", "used_percent":100.0, "reset_at":now + 300},
            {"key":"7d", "used_percent":100.0, "reset_at":weekly_reset},
        ])).await;
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "exhausted");
        assert_eq!(pool.lock().unwrap().next_auto_resume(now), Some(weekly_reset));
        assert!(pool.lock().unwrap().lane_views(now).iter().all(|v| v.resume_at == weekly_reset));

        // The short window has rolled over, but the weekly one still blocks.
        bank(&store, at, json!([
            {"key":"5h", "used_percent":100.0, "reset_at":now - 60},
            {"key":"7d", "used_percent":100.0, "reset_at":weekly_reset},
        ])).await;
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "exhausted");

        bank(&store, at, json!([
            {"key":"5h", "used_percent":100.0, "reset_at":now - 60},
            {"key":"7d", "used_percent":100.0, "reset_at":now - 1},
        ])).await;
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "available");
    }

    /// A stale percentage below the provider limit must not stop sales.
    #[tokio::test]
    async fn a_stale_reading_leaves_the_account_selling_rather_than_guessing() {
        let store = gated_store(239_000).await;
        let now = now_secs();
        store.set_tool_sell_window_limit("claude", "a@b.io", 80).await.unwrap();
        bank(
            &store,
            now - crate::commands::usage::GATE_SNAPSHOT_MAX_AGE - 60,
            serde_json::json!([{"key":"5h","used_percent":90.0,"reset_at":now + 9_000,"window_seconds":18_000}]),
        )
        .await;
        let pool = StdMutex::new(AccountPool::new(asale_client_core::Strategy::FillFirst));
        rebuild_pool(&store, &pool).await;
        assert_eq!(status_of(&pool), "available");
    }
}

//! Client configuration: the daemon's own identity, the upstream proxy
//! preference, free-form settings, and the consume-mode switch.

use crate::state::AppState;
use asale_client_core::{http, store::LocalStore};
use serde_json::{json, Value};
use super::{R, err, now_secs};
use crate::cmd_err;
use std::sync::OnceLock;

const CLIENT_NAME: &str = "client_name";
const MAX_CLIENT_NAME: usize = 100;

fn machine_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let hostname = hostname::get().unwrap_or_default();
        let name: String = hostname.to_string_lossy().trim().chars()
            .filter(|c| !c.is_control())
            .take(MAX_CLIENT_NAME)
            .collect();
        if name.trim().is_empty() { "asale-client".into() } else { name.trim().into() }
    })
}

pub(crate) async fn client_name(store: &LocalStore) -> anyhow::Result<String> {
    let saved = store.get_setting(CLIENT_NAME).await?.unwrap_or_default();
    Ok(if saved.trim().is_empty() { machine_name().into() } else { saved })
}

pub async fn client_identity_settings(state: &AppState) -> R<Value> {
    let saved = state.store.get_setting(CLIENT_NAME).await.map_err(err)?.unwrap_or_default();
    let device_id = state.device_id();
    let ip = state.client_identity_ip.read().await.as_ref()
        .filter(|(id, _)| id == &device_id)
        .map(|(_, ip)| ip.clone());
    Ok(json!({ "name": saved, "default_name": machine_name(), "ip": ip }))
}

pub async fn set_client_name(state: &AppState, name: String) -> R<Value> {
    let name = name.trim();
    if name.chars().count() > MAX_CLIENT_NAME || name.chars().any(char::is_control) {
        return Err(cmd_err!("errors.settings.invalidClientName", "Client name must be at most 100 characters and contain no control characters"));
    }
    state.store.set_setting(CLIENT_NAME, name).await.map_err(err)?;
    let synced = sync_client_identity(state).await.unwrap_or(false);
    let mut result = client_identity_settings(state).await?;
    result["synced"] = json!(synced);
    Ok(result)
}

/// Refresh the server-observed IP and publish the saved name. Works without
/// an open seller session and does not rotate the publisher's token.
pub(crate) async fn sync_client_identity(state: &AppState) -> R<bool> {
    let _sync = state.client_identity_sync.lock().await;
    if crate::keychain::get("access_token").map_err(err)?.is_none() {
        return Ok(false);
    }
    let device_id = state.device_id();
    let pubkey = state.identity().public_key_b64();
    let body = json!({
        "device_id": device_id,
        "device_pubkey": pubkey,
        "client_name": client_name(&state.store).await.map_err(err)?,
    });
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        super::server_client::authed(state, reqwest::Method::PUT, "/api/v1/devices", Some(body)),
    ).await.map_err(err)??;
    if let Some(ip) = response["client_ip"].as_str() {
        *state.client_identity_ip.write().await = Some((device_id, ip.into()));
    }
    Ok(true)
}

/// Return the client endpoint config.
pub fn client_config(state: &AppState) -> Value {
    json!({
        "server_api_base": state.cfg.server_api_base,
        "gateway_api_base": state.cfg.gateway_api_base,
        "gateway_ws_url": state.cfg.gateway_ws_url,
        "proxy_port": state.cfg.proxy_port,
        "device_id": state.device_id(),
    })
}

/// Daemon self-description (version, data dir, where it listens) — shown on the
/// Settings page in browser mode where the desktop shell's autostart/updater
/// don't exist.
///
/// The listen address is here because the Settings page offers "open this in a
/// browser", and that offer means two very different things depending on it: on
/// loopback the app is reachable only from this machine, on any other address
/// the daemon token is the only thing between the network and the user's
/// credentials. A page that hands out a URL has to be able to say which.
/// Whether the platform has refused this build as too old, and what it wants.
///
/// `null` when there is nothing to say, so the window can render the banner on
/// a truthy check without a second field meaning "but not really".
///
/// A poll rather than a push: the refusal happens in the publisher's connect
/// loop and in the local proxy, neither of which has a channel to the window,
/// and the shell is already polling this daemon every few seconds.
pub fn upgrade_notice() -> Value {
    match asale_client_core::upgrade::get() {
        Some(n) => json!({"current": n.current, "min": n.min, "path": n.path}),
        None => Value::Null,
    }
}

/// This seller's standing with the matcher: `{score, min_score, deprioritised}`,
/// or `null` before the gateway has reported one.
pub fn seller_status() -> Value {
    match asale_client_core::seller_status::get() {
        Some(s) => json!({
            "score": s.score,
            "min_score": s.min_score,
            "deprioritised": s.deprioritised(),
        }),
        None => Value::Null,
    }
}

pub fn daemon_info() -> Value {
    let bound = crate::bound_addr();
    json!({
        "name": "asaled",
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "data_dir": crate::state::data_dir(),
        // Null before the listener is up (the very first RPCs of a cold start
        // reach this through the desktop shell's in-process daemon).
        "bind": bound.map(|a| a.to_string()),
        "port": bound.map(|a| a.port()),
        "remote": bound.map(|a| a.ip().is_unspecified() || !a.ip().is_loopback()),
    })
}

/// Settings key holding the encoded `ProxyPref`.
pub const PROXY_KEY: &str = "upstream_proxy";

/// Load the saved preference and apply it to the shared HTTP clients. Called at
/// daemon startup, before anything talks to a provider.
pub async fn load_proxy_pref(store: &asale_client_core::store::LocalStore) -> anyhow::Result<()> {
    let saved = store.get_setting(PROXY_KEY).await?;
    let enabled = store.get_setting(asale_client_core::store::UPSTREAM_PROXY_ENABLED_KEY).await?;
    http::set_preference(http::ProxyPref::from_setting(saved.as_deref()));
    http::set_proxy_enabled(enabled.as_deref() == Some("1"));
    Ok(())
}

/// Current proxy configuration for the Settings page.
pub fn proxy_settings() -> Value {
    let pref = http::preference();
    json!({
        "enabled": http::proxy_enabled(),
        "mode": pref.mode(),                       // auto | off | manual
        "url": match &pref {
            http::ProxyPref::Manual(u) => u.clone(),
            _ => String::new(),
        },
        // What the daemon would actually dial right now, however it was decided.
        "effective": http::upstream_proxy(),
        // Set in the environment, this outranks the saved preference; the UI
        // surfaces it so the setting never looks silently ignored.
        "env_override": http::proxy_enabled().then(http::env_override).flatten(),
        "env_var": http::PROXY_ENV,
    })
}

pub(crate) fn parse_proxy_pref(mode: &str, url: &str) -> R<http::ProxyPref> {
    Ok(match mode {
        "auto" => http::ProxyPref::Auto,
        "off" => http::ProxyPref::Direct,
        "manual" => {
            let url = url.trim().to_string();
            http::validate(&url).map_err(|_| cmd_err!(
                "errors.settings.invalidProxyUrl", "Enter a valid HTTP, HTTPS or SOCKS5 proxy address."
            ))?;
            http::ProxyPref::Manual(url)
        }
        other => {
            return Err(cmd_err!(
                "errors.settings.unknownProxyMode",
                format!("unknown proxy mode: {other}"),
                value = other
            ))
        }
    })
}

pub async fn set_proxy_enabled(state: &AppState, enabled: bool) -> R<Value> {
    let _settings = state.upstream_proxy_settings.lock().await;
    state.store.set_setting(
        asale_client_core::store::UPSTREAM_PROXY_ENABLED_KEY,
        if enabled { "1" } else { "0" },
    ).await.map_err(err)?;
    http::set_proxy_enabled(enabled);
    Ok(proxy_settings())
}

pub(crate) fn require_proxy_enabled() -> R<()> {
    if http::proxy_enabled() {
        Ok(())
    } else {
        Err(cmd_err!("errors.settings.proxyDisabled", "Enable upstream proxy in Settings to use this option."))
    }
}

/// Persist and apply the default route for upstream provider traffic.
pub async fn set_proxy_settings(state: &AppState, mode: String, url: String) -> R<Value> {
    let _settings = state.upstream_proxy_settings.lock().await;
    require_proxy_enabled()?;
    let pref = parse_proxy_pref(&mode, &url)?;
    state.store.set_setting(PROXY_KEY, &pref.to_setting()).await.map_err(err)?;
    let pref_mode = pref.mode();
    http::set_preference(pref);
    tracing::info!(mode = pref_mode, "upstream proxy preference changed");
    Ok(proxy_settings())
}

/// Check whether provider endpoints are reachable through a candidate proxy —
/// `mode`/`url` describe what to test, so a user can verify *before* saving.
///
/// The probe asks Anthropic's OAuth token endpoint to refresh a deliberately
/// invalid token. Any answer naming the token means we got through; a 403 means
/// the connection itself was refused (region block). Nothing real is sent, so
/// this can never rotate or invalidate a stored credential.
pub async fn test_proxy(mode: String, url: String) -> R<Value> {
    require_proxy_enabled()?;
    let candidate = match mode.as_str() {
        // What auto *would* pick, not what the saved preference resolves to:
        // the point is to check the mode on screen before it is committed.
        "auto" => http::auto_proxy(),
        "off" => None,
        "manual" => {
            let url = url.trim().to_string();
            http::validate(&url)?;
            Some(url)
        }
        other => {
            return Err(cmd_err!(
                "errors.settings.unknownProxyMode",
                format!("unknown proxy mode: {other}"),
                value = other
            ))
        }
    };
    let started = std::time::Instant::now();
    let resp = http::build(candidate.as_deref())
        .post("https://api.anthropic.com/v1/oauth/token")
        .json(&json!({
            "grant_type": "refresh_token",
            "refresh_token": "asale-connectivity-probe-invalid-token",
            "client_id": crate::oauth::claude_client_id(),
        }))
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await;
    let ms = started.elapsed().as_millis() as u64;
    let (ok, detail) = match resp {
        // 403 is the region block answering; every other status means the
        // endpoint itself replied and only rejected the dummy token.
        Ok(r) if r.status() == reqwest::StatusCode::FORBIDDEN => (false, "blocked".to_string()),
        Ok(r) => return Ok(json!({ "ok": true, "detail": r.status().as_u16().to_string(), "ms": ms, "proxy": candidate })),
        Err(e) => (false, e.to_string()),
    };
    Ok(json!({ "ok": ok, "detail": detail, "ms": ms, "proxy": candidate }))
}

/// Settings passthrough.
pub async fn get_setting(state: &AppState, key: String) -> R<Option<String>> {
    state.store.get_setting(&key).await.map_err(err)
}

pub async fn set_setting(state: &AppState, key: String, value: String) -> R<()> {
    if crate::update_policy::reserved(&key) {
        if key == "auto_update" && value == "0" {
            return crate::update_policy::save(state, "off").await.map(|_| ());
        }
        return Err("Use the update and security settings".into());
    }
    state.store.set_setting(&key, &value).await.map_err(err)
}

/// Set the consumer routing mode: direct | market | auto (persisted).
pub async fn consume_set_mode(state: &AppState, mode: String) -> R<Value> {
    if !matches!(mode.as_str(), "direct" | "market" | "auto") {
        return Err(cmd_err!("errors.settings.badConsumeMode", "mode must be direct | market | auto"));
    }
    state.store.set_setting("consume_mode", &mode).await.map_err(err)?;
    consume_get_mode(state).await
}

/// Current mode plus which providers could serve direct right now — the UI
/// uses this to explain the effective route.
pub async fn consume_get_mode(state: &AppState) -> R<Value> {
    let mode = state
        .store
        .get_setting("consume_mode")
        .await
        .map_err(err)?
        .unwrap_or_else(|| "market".to_string());
    let now = now_secs();
    let (claude, gemini) = {
        let pool = state.pool.lock().map_err(|_| "pool lock poisoned".to_string())?;
        (
            asale_protocol::ids::Provider::ALL.iter().filter(|p| p.is_claude_family()).any(|p| pool.any_available(p.as_str(), now)),
            pool.any_available("gemini", now),
        )
    };
    Ok(json!({
        "mode": mode,
        "direct_available": {"claude": claude, "gemini": gemini},
    }))
}

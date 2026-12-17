//! Usage and rate-limit views: what this device sold, bought and used, and
//! how much of each provider's subscription window is left.

use crate::keychain;
use crate::state::AppState;
use asale_client_core::store::{LocalStore, ToolRow};
use asale_client_core::{discovery, Provider};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use super::server_client::authed;
use super::{R, day_start_ts, day_str, err, now_secs};
use crate::cmd_err;

/// What the account *sold* over a period (day / week / month / all): tokens,
/// earnings and call count, for the tray, the dashboard tile and the share card.
///
/// The earnings come from the server's ledger, because that is the only place
/// they exist. A local `provider_records` row is written the moment a call is
/// served — before anyone has priced it — with `amount_usdt = 0`, and nothing
/// fills it in afterwards except a manual "对账" run on the Records page (which
/// only reaches back 150 tasks). So every sell-side earnings figure in the app
/// read 0.00 against a real token count and a real call count, which reads as
/// "you earned nothing" rather than "this number is not known here".
///
/// The reply is cached for [`SOLD_TTL`] and falls back to the local rows when
/// the server cannot be reached, so the tray's few-second poll still costs at
/// most one request per half-minute and an offline device still has tokens and
/// counts to show.
///
/// The subscription category is derived by the UI from `publish_limits` +
/// `list_accounts` (capacity vs. window usage), so it is not repeated here.
pub async fn usage_summary(state: &AppState, period: String) -> R<Value> {
    if let Some(sold) = server_sold_summary(state, &period).await {
        return Ok(json!({ "period": period, "sold": sold, "source": "server" }));
    }
    // Cutoff in unix seconds; `None` = all-time.
    let since: Option<i64> = match period.as_str() {
        "day" => Some(day_start_ts()),
        "week" => Some(now_secs() - 7 * 86400),
        "month" => Some(now_secs() - 30 * 86400),
        _ => None, // "all"
    };
    let sold = state.store.sold_summary(since).await.map_err(err)?;
    Ok(json!({
        "period": period,
        "sold": { "tokens": sold.0, "amount_usdt": sold.1, "count": sold.2 },
        "source": "local",
    }))
}

/// How long a settled-earnings reading counts as current.
const SOLD_TTL: i64 = 30;
/// How long the tray will wait for it. Short, and shorter than the poll it
/// feeds: this is a number in the corner of a status panel, and a server that
/// is taking its time should cost one stale figure rather than a queue of
/// in-flight requests.
const SOLD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);

/// The sell-side headline off the server's ledger, cached per period. `None`
/// means the server did not answer — signed out, offline, or a bad gateway —
/// and the caller should fall back to what this device recorded itself.
async fn server_sold_summary(state: &AppState, period: &str) -> Option<Value> {
    let now = now_secs();
    if let Some((at, cached)) = state.sold_cache.read().await.get(period) {
        if now - at < SOLD_TTL {
            return cached.clone();
        }
    }
    let answer = tokio::time::timeout(
        SOLD_TIMEOUT,
        authed(
            state,
            reqwest::Method::GET,
            &format!("/api/v1/me/usage?role=provider&period={period}"),
            None,
        ),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .map(|v| sold_bucket(&v));
    state.sold_cache.write().await.insert(period.to_string(), (now, answer.clone()));
    answer
}

/// The three figures the sell-side headline needs, out of a `/me/usage` body.
///
/// Split out so the field names — the one thing that silently turns a real
/// figure back into 0.00 if the server ever renames them — are covered by a
/// test rather than by a round trip.
fn sold_bucket(v: &Value) -> Value {
    json!({
        "tokens": v["total_tokens"].as_i64().unwrap_or(0),
        // `total_amount` on the provider side is `provider_income` — the money
        // after the platform's cut, which is what was earned.
        "amount_usdt": v["total_amount"].as_i64().unwrap_or(0),
        "count": v["conversations"].as_i64().unwrap_or(0),
    })
}

/// The buy-side usage dashboard, straight from the server's ledger.
///
/// There is no local copy to fall back to, and that is the point: the client's
/// own mirror of the calls it relayed recorded an amount of zero for every one
/// of them (it never learns the price) and took its token counts off the relayed
/// response rather than off what was billed, so on a cached turn it disagreed
/// with the invoice by most of the prompt. A page that cannot be right is worse
/// than a page that says it is offline.
async fn bought_overview(state: &AppState, period: &str) -> R<Value> {
    server_overview(state, "consumer", period).await
}

/// One side of the trade, as the ledger has it.
async fn server_overview(state: &AppState, role: &str, period: &str) -> R<Value> {
    authed(
        state,
        reqwest::Method::GET,
        &format!("/api/v1/me/usage?role={role}&period={period}"),
        None,
    )
    .await
}

/// Full usage dashboard for the Usage page (mirrors TokenTracker's overview):
/// headline totals, per-model breakdown, a per-day table, a heatmap series and
/// rolling stats. `scope` picks the record source — `sold` (provider_records) or
/// `used` (local CLI logs); `bought` is answered by the server, which is the
/// only side that knows what a call cost. `period` bounds the headline / table /
/// model breakdown; the heatmap spans the last ~150 days.
pub async fn usage_overview(state: &AppState, period: String, scope: String) -> R<Value> {
    // The server already returns this page's exact shape, so it is handed
    // through rather than re-derived.
    if scope == "bought" {
        return bought_overview(state, &period).await;
    }
    // The sell side is the ledger's answer too, for the money if nothing else:
    // the local rows carry `amount_usdt = 0` until someone reconciles by hand
    // (see `usage_summary`), so the page's earnings line was either zero or,
    // because it hides a zero, missing. A device that cannot reach the server
    // still has its own tokens and counts, so a failure falls through to the
    // local aggregation rather than emptying the page.
    if scope == "sold" {
        match server_overview(state, "provider", &period).await {
            Ok(v) => return Ok(v),
            Err(e) => tracing::warn!(error = %e.message, "sell-side usage: server unreachable, showing this device's own records"),
        }
    }
    // Fold any newly-inserted ledger rows into the snapshot first (incremental —
    // only rows added since the last run are scanned), then read the snapshot.
    state.store.aggregate_usage().await.map_err(err)?;
    // Fold local AI-CLI session logs so "我使用的" reflects current usage.
    let _ = crate::usage_scan::scan_claude_logs(&state.store).await;

    let sources: &[&str] = match scope.as_str() {
        "sold" => &["sold"],
        _ => &["used"], // "used" (default) = local CLI usage
    };
    let now = now_secs();
    let since: Option<String> = match period.as_str() {
        "day" => Some(day_str(day_start_ts())),
        "week" => Some(day_str(now - 7 * 86400)),
        "month" => Some(day_str(now - 30 * 86400)),
        _ => None, // "total"
    };
    let sd = since.as_deref();

    let (total_tokens, total_amount, conversations) = state.store.agg_totals(sources, sd).await.map_err(err)?;

    let models: Vec<Value> = state
        .store
        .agg_by_model(sources, sd, 12)
        .await
        .map_err(err)?
        .into_iter()
        .map(|(model, tokens, count)| {
            let share = if total_tokens > 0 { tokens as f64 / total_tokens as f64 * 100.0 } else { 0.0 };
            json!({ "model": model, "tokens": tokens, "count": count, "share": share })
        })
        .collect();

    let daily: Vec<Value> = state
        .store
        .agg_by_day(sources, sd)
        .await
        .map_err(err)?
        .into_iter()
        .map(|(date, total, input, output, cache, count)| {
            json!({ "date": date, "total": total, "input": input, "output": output, "cache": cache, "count": count })
        })
        .collect();

    let heatmap_since = day_str(now - 150 * 86400);
    let heatmap: Vec<Value> = state
        .store
        .agg_by_day(sources, Some(&heatmap_since))
        .await
        .map_err(err)?
        .into_iter()
        .map(|(date, total, _i, _o, _c, _n)| json!({ "date": date, "tokens": total }))
        .collect();

    let (active_days, first_day) = state.store.agg_active(sources).await.map_err(err)?;
    let d7 = state.store.agg_totals(sources, Some(&day_str(now - 7 * 86400))).await.map_err(err)?.0;
    let d30 = state.store.agg_totals(sources, Some(&day_str(now - 30 * 86400))).await.map_err(err)?.0;
    let all_time = state.store.agg_totals(sources, None).await.map_err(err)?.0;
    let avg = if active_days > 0 { all_time / active_days } else { 0 };

    Ok(json!({
        "period": period,
        "scope": scope,
        "total_tokens": total_tokens,
        "total_amount": total_amount,
        "conversations": conversations,
        "models": models,
        "daily": daily,
        "heatmap": heatmap,
        "stats": { "d7": d7, "d30": d30, "avg": avg, "active_days": active_days, "first_day": first_day },
    }))
}

/// What is connected per provider: `provider -> (account count, representative
/// plan)`. The plan is a label for the card; nothing is sized against it here.
pub(crate) async fn provider_caps(state: &AppState) -> R<std::collections::HashMap<String, (i64, Option<String>)>> {
    let tools = state.store.list_tools().await.map_err(err)?;
    let mut caps: std::collections::HashMap<String, (i64, Option<String>)> = std::collections::HashMap::new();
    for tool in &tools {
        if Provider::from_str_opt(&tool.provider).is_none() { continue }
        // Prefer the plan captured at OAuth/import time, else the tools column.
        let plan = state
            .store
            .get_setting(&format!("plan:{}:{}", tool.provider, tool.account_id))
            .await
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
            .or_else(|| tool.plan.clone());
        let entry = caps.entry(tool.provider.clone()).or_insert((0, None));
        entry.0 += 1;
        if entry.1.is_none() {
            entry.1 = plan;
        }
    }
    Ok(caps)
}

/// Rate-limit / quota windows per provider for the Limits page (mirrors
/// TokenTracker's usage-limits payload). Each provider reports whether it is
/// connected, a plan label, and a list of windows with `used_percent`, an
/// absolute `reset_at` (unix seconds), and `window_seconds` so the UI can
/// compute pace markers and reset countdowns. The windows are whichever ones
/// the provider itself keeps — not a fixed 5h/daily pair, which named both of
/// Codex's wrong.
///
/// `live` says whether those windows are the provider's own numbers, `as_of`
/// when they were measured for the providers whose numbers are banked rather
/// than fetched, and `fallback_reason` why they are not the provider's when a
/// read was attempted and failed. Without that last field a geo-blocked
/// upstream (403 "Request not allowed" — the usual state when no upstream proxy
/// is configured) silently degrades to a served-vs-cap estimate that looks like
/// real data and hides whole windows, e.g. the weekly per-model ones.
pub async fn usage_limits(state: &AppState, force: Option<bool>) -> R<Value> {
    let force = force.unwrap_or(false);
    let caps = provider_caps(state).await?;
    let tools = state.store.list_tools().await.map_err(err)?;
    let mut providers = Vec::new();
    for provider in asale_protocol::ids::subscribable_providers().iter().map(|p| p.as_str()).filter(|p| *p != "gemini") {
        let (accounts, plan) = caps.get(provider).cloned().unwrap_or((0, None));
        if accounts == 0 {
            providers.push(json!({ "id": provider, "connected": false }));
            continue;
        }

        // The provider's *real* rate-limit windows, or none at all.
        //
        // There used to be a fallback here: this device's own sales against a
        // guessed plan cap, drawn in the same bars under an "estimate" chip. It
        // was the same invented number that used to gate the lanes, and it read
        // 100% over subscriptions that were nowhere near spent. A card that says
        // "the vendor publishes nothing here" is the honest version.
        //
        // `stale_reason` and `fallback_reason` are different answers to
        // different questions and must not be collapsed: the first says why a
        // real reading could not be refreshed, the second why there is no real
        // reading at all.
        let (windows, live, as_of, stale_reason, fallback_reason) =
            match live_windows(state, provider, &tools, force).await {
                LiveWindows::Ok { windows, as_of, stale_reason } => (windows, true, as_of, stale_reason, None),
                LiveWindows::Failed(e) => (json!([]), false, None, None, Some(e)),
                // Not an error, but still owed an explanation: without one the
                // empty card is a blank with nothing behind it.
                _ => (json!([]), false, None, None, None),
            };

        let login_expired = provider == "codex" && [stale_reason.as_deref(), fallback_reason.as_deref()]
            .into_iter().flatten().any(|reason| reason.ends_with(": token_expired"));
        providers.push(json!({
            "id": provider,
            "connected": true,
            "plan_label": plan,
            "windows": windows,
            "live": live,
            "as_of": as_of,
            "stale_reason": stale_reason,
            "fallback_reason": fallback_reason,
            "login_expired": login_expired,
        }));
    }
    Ok(json!({ "providers": providers }))
}

/// Whether this provider answers a usage endpoint that costs no subscription
/// quota to read — the mechanism that can be asked while the account is idle.
///
/// Each is a different URL answering a different shape, normalised by its own
/// `fetch_*_windows` below; what they have in common is the only thing this
/// predicate is asked about: the reading is free, so it can be taken on a
/// timer rather than bought with a request.
pub(crate) fn has_usage_endpoint(provider: &str) -> bool {
    quota_source(provider) == Some(asale_protocol::QuotaSource::Endpoint)
}

/// Where this provider's real utilisation can be read, per
/// `asale_protocol::providers` — the same field the header-banking path reads,
/// so "can be asked while idle" and "can only be listened to" cannot disagree.
fn quota_source(provider: &str) -> Option<asale_protocol::QuotaSource> {
    Provider::from_str_opt(provider).map(|p| asale_protocol::spec(p).quota)
}

/// The real rate-limit windows for a provider, however that provider can be
/// asked. Three mechanisms exist and they are not interchangeable:
///
///   - Claude, Gemini and Kimi answer a dedicated endpoint that spends no
///     quota (`oauth/usage`, `cloudcode-pa:retrieveUserQuota`,
///     `coding/v1/usages`), so they are fetched live and cached briefly.
///   - Codex has no endpoint a ChatGPT bearer may read; its numbers only ride
///     back on `x-codex-*` headers attached to an accepted API call. Those are
///     banked whenever this device serves a Codex task, and topped up by a
///     minimal probe when the bank is stale.
///   - xAI has neither an endpoint nor a probe worth buying: what it
///     volunteers is an `x-ratelimit-*` block on the responses it already
///     serves, so its readings are banked from the serving path and never
///     refreshed while idle. An account that has not sold anything yet reports
///     nothing, which is the honest answer.
///
/// Everything else reports nothing at all, and says so rather than quietly
/// becoming an estimate.
///
/// Whichever route was taken, a read that fails falls back to the last one that
/// worked before it falls back to the estimate. `oauth/usage` shares Claude
/// Code's own budget and answers 429 for minutes at a time on a busy account —
/// and replacing a real 94% with an estimated 0% for the duration is the worst
/// of the three answers available. Yesterday's real number, labelled with its
/// age, is worth more than a fresh guess.
pub(crate) async fn live_windows(state: &AppState, provider: &str, tools: &[ToolRow], force: bool) -> LiveWindows {
    let outcome = match provider {
        p if has_usage_endpoint(p) => endpoint_windows_cached(state, provider, tools, force).await,
        "codex" => codex_windows(state, provider, tools, force).await,
        // xAI volunteers `x-ratelimit-*` on the responses it serves and answers
        // nothing that could be asked while idle, so the bank is the whole
        // mechanism — there is no probe to fall back on. Codex is header-sourced
        // too but has a probe, which is why it is named above rather than here.
        p if matches!(quota_source(p), Some(asale_protocol::QuotaSource::Headers(_))) => {
            match banked_quota(state, provider, tools).await {
                Some((at, windows)) => LiveWindows::Ok { windows, as_of: Some(at), stale_reason: None },
                None => LiveWindows::Unsupported,
            }
        }
        _ => return LiveWindows::Unsupported,
    };
    if let LiveWindows::Failed(reason) = &outcome {
        if let Some((at, windows)) = banked_quota(state, provider, tools).await {
            return LiveWindows::Ok { windows, as_of: Some(at), stale_reason: Some(reason.clone()) };
        }
    }
    outcome
}

/// Outcome of a live rate-limit read.
pub(crate) enum LiveWindows {
    /// The provider's own windows (a JSON array of LimitWindow). `as_of` is
    /// when they were measured, for readings that are banked rather than
    /// fetched on demand — an hour-old snapshot is still the provider's own
    /// number, but the page has to be able to say how old it is. `stale_reason`
    /// is set when a refresh was attempted and failed, so the age has an
    /// explanation rather than just being a number that stops moving.
    Ok { windows: Value, as_of: Option<i64>, stale_reason: Option<String> },
    /// This provider exposes no usage endpoint we can read.
    Unsupported,
    /// A read was attempted and failed; the string says why, verbatim enough to
    /// act on (HTTP status + upstream message, or the transport error).
    Failed(String),
}

/// Live rate-limit windows from a provider's own usage endpoint, cached per
/// provider (60s on success — Claude's endpoint shares Claude Code's budget and
/// 429s easily; on failure long enough that a page poll every 30s does not
/// queue up 12-second timeouts). `force` bypasses the cache.
///
/// A 429 waits considerably longer than other failures. It is not a transient
/// glitch worth retrying at once — it means this account has spent the budget
/// the endpoint shares with the vendor's own CLI, and it clears in minutes, not
/// seconds. Re-asking every half minute could not succeed and only deepens the
/// hole the account is already in.
pub(crate) async fn endpoint_windows_cached(
    state: &AppState,
    provider: &str,
    tools: &[ToolRow],
    force: bool,
) -> LiveWindows {
    if !has_usage_endpoint(provider) {
        return LiveWindows::Unsupported;
    }
    const TTL: i64 = 60;
    const FAIL_TTL: i64 = 30;
    const RATE_LIMITED_TTL: i64 = 5 * 60;
    let now = now_secs();
    if !force {
        let cache = state.limits_cache.read().await;
        if let Some((at, cached)) = cache.get(provider) {
            let ttl = match cached {
                Ok(_) => TTL,
                Err(e) if is_rate_limited(e) => RATE_LIMITED_TTL,
                Err(_) => FAIL_TTL,
            };
            if now - at < ttl {
                return match cached {
                    Ok(w) => LiveWindows::Ok { windows: w.clone(), as_of: None, stale_reason: None },
                    Err(e) => LiveWindows::Failed(e.clone()),
                };
            }
        }
    }
    // Any account in the family can answer for the subscription, so try each in
    // turn: one CLI-imported row with no token of its own must not blank the
    // page while another account could have answered.
    let mut last_err: Option<String> = None;
    for account in tools.iter().filter(|t| t.provider == provider) {
        if !crate::claude_refresh::may_poll(&state.store, account, now).await {
            continue;
        }
        let key = keychain::token_ref(provider, &account.account_id);
        let Some(token) = keychain::get(&key).ok().flatten() else {
            last_err = Some(format!("{}: no OAuth token in the local secret store", account.account_id));
            continue;
        };
        match fetch_provider_windows(state, account, &token).await {
            Ok(w) => {
                let v = Value::Array(w);
                // Bank it: the next 429 — and on a busy account there will be
                // one — then still has a real reading to show.
                if record_quota_windows(&state.store, provider, &account.account_id, &v).await {
                    let now = now_secs();
                    let gate = v.as_array().and_then(|w| asale_client_core::quota::gate_from_windows(w, now));
                    let changed = state.pool.lock().is_ok_and(|mut pool| {
                        pool.update_sell_window(provider, &account.account_id, gate.as_ref(), now + GATE_SNAPSHOT_MAX_AGE)
                    });
                    if changed {
                        if let Some(publisher) = state.publisher.read().await.as_ref() {
                            publisher.nudge();
                        }
                    }
                }
                state.limits_cache.write().await.insert(provider.to_string(), (now, Ok(v.clone())));
                return LiveWindows::Ok { windows: v, as_of: None, stale_reason: None };
            }
            Err(e) => last_err = Some(format!("{}: {e}", account.account_id)),
        }
    }
    match last_err {
        Some(reason) => {
            state.limits_cache.write().await.insert(provider.to_string(), (now, Err(reason.clone())));
            LiveWindows::Failed(reason)
        }
        None => LiveWindows::Unsupported, // no accounts in this family at all
    }
}

/// Ask one account's provider for its own rate-limit windows, whichever
/// endpoint that provider keeps them behind.
///
/// The account supplies its proxy preference and the id used to
/// store per-account provider metadata.
pub(crate) async fn fetch_provider_windows(
    state: &AppState,
    account: &ToolRow,
    token: &str,
) -> R<Vec<Value>> {
    let provider = account.provider.as_str();
    match provider {
        p if asale_protocol::ids::is_claude_family(p) => {
            let http = asale_client_core::http::for_subscription(&account.sell_proxy);
            fetch_claude_windows(&http, token).await
        }
        "gemini" => {
            let http = asale_client_core::http::for_subscription(&account.sell_proxy);
            fetch_gemini_windows(&http, state, &account.account_id, token).await
        }
        "antigravity" => fetch_antigravity_windows(&state.store, &account.account_id, token).await,
        "kimi" => {
            let http = asale_client_core::http::for_subscription(&account.sell_proxy);
            fetch_kimi_windows(&http, token).await
        }
        _ => Err(cmd_err!("errors.usage.noWindows", format!("{provider} publishes no usage endpoint"))),
    }
}

async fn fetch_antigravity_windows(store: &LocalStore, account_id: &str, token: &str) -> R<Vec<Value>> {
    let (project, proxy) = crate::publisher::antigravity_quota_route(store, account_id).await
        .ok_or_else(|| cmd_err!("errors.usage.noWindows", "Antigravity has no verified project on this device"))?;
    let http = asale_client_core::http::for_antigravity(&proxy);
    let body = asale_client_core::antigravity::model_quota(&http, token, &project).await.map_err(|error| {
        if let Some(upstream) = error.downcast_ref::<asale_client_core::antigravity::ApiError>() {
            err(format!("Antigravity quota endpoint returned HTTP {}", upstream.status))
        } else {
            err("Could not read Antigravity model quotas")
        }
    })?;
    let windows = normalize_antigravity_buckets(&body);
    if windows.is_empty() {
        return Err(cmd_err!("errors.usage.noWindows", "Antigravity returned no model quota readings"));
    }
    Ok(windows)
}

fn normalize_antigravity_buckets(body: &Value) -> Vec<Value> {
    let mut rows = BTreeMap::new();
    for bucket in body["buckets"].as_array().into_iter().flatten() {
        let Some(model) = bucket["modelId"].as_str().map(str::trim).filter(|s| !s.is_empty()) else { continue };
        let model = model.trim_start_matches("models/");
        if model.is_empty() { continue; }
        let Some(free) = bucket["remainingFraction"].as_f64().filter(|f| (0.0..=1.0).contains(f)) else { continue };
        let reset = asale_client_core::quota::parse_reset_at(&bucket["resetTime"]);
        let used = (1.0 - free) * 100.0;
        let row = rows.entry(model).or_insert((used, reset));
        if used > row.0 || (used == row.0 && reset > row.1) {
            *row = (used, reset);
        }
    }
    // This RPC publishes a reset instant, but no window length or account total.
    rows.into_iter().map(|(model, (used, reset))| json!({
        "key": format!("ws_{model}"), "label": model,
        "used_percent": used, "reset_at": reset, "window_seconds": 0,
    })).collect()
}

/// Fetch + normalize Claude's OAuth usage windows into our LimitWindow shape.
/// The `Err` string is user-facing: it is what the Limits page shows to explain
/// an estimate, so it names the status and the upstream's own message.
async fn fetch_claude_windows(http: &reqwest::Client, access_token: &str) -> R<Vec<Value>> {
    let resp = http
        .get("https://api.anthropic.com/api/oauth/usage")
        .header("Authorization", format!("Bearer {access_token}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("Accept", "application/json")
        .timeout(std::time::Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| {
            cmd_err!(
                "errors.usage.upstreamUnreachable",
                format!("request to api.anthropic.com failed: {e}"),
                detail = e.to_string()
            )
        })?;
    let status = resp.status();
    if !status.is_success() {
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let msg = body.pointer("/error/message").and_then(|v| v.as_str()).unwrap_or_default();
        return Err(match (status.as_u16(), msg) {
            // What a geo-blocked region answers to *every* request, including
            // unauthenticated ones — the fix is an upstream proxy, not a re-login.
            (403, m) if m.contains("not allowed") => cmd_err!(
                "errors.usage.regionBlocked",
                format!("HTTP 403 {m} (region-blocked upstream)"),
                detail = m
            ),
            (_, "") => cmd_err!(
                "errors.usage.upstreamStatus",
                format!("HTTP {status}"),
                status = status.as_u16(),
                detail = ""
            ),
            (code, m) => cmd_err!(
                "errors.usage.upstreamStatus",
                format!("HTTP {code} {m}"),
                status = code,
                detail = m
            ),
        });
    }
    let body: Value = resp.json().await.map_err(|e| cmd_err!("errors.usage.unreadable", format!("unreadable usage response: {e}"), detail = e.to_string()))?;
    let windows = normalize_claude_windows(&body);
    if windows.is_empty() {
        Err(cmd_err!("errors.usage.noWindows", "usage endpoint returned no rate-limit windows"))
    } else {
        Ok(windows)
    }
}

/// Map an `oauth/usage` body onto our LimitWindow shape. Split from the request
/// so the mapping — which windows we surface and how they are labelled — is
/// testable without a token.
pub fn normalize_claude_windows(body: &Value) -> Vec<Value> {
    let mut windows = Vec::new();
    let mk = |key: &str, label: &str, w: &Value, secs: i64| -> Option<Value> {
        let util = w.get("utilization")?.as_f64()?;
        let reset = w.get("resets_at").and_then(|v| v.as_str());
        Some(json!({ "key": key, "label": label, "used_percent": util, "reset_at": reset, "window_seconds": secs }))
    };
    if let Some(w) = body.get("five_hour").filter(|v| v.is_object()) {
        if let Some(x) = mk("5h", "5h", w, 18_000) {
            windows.push(x);
        }
    }
    if let Some(w) = body.get("seven_day").filter(|v| v.is_object()) {
        if let Some(x) = mk("7d", "7d", w, 604_800) {
            windows.push(x);
        }
    }
    if let Some(w) = body.get("seven_day_opus").filter(|v| v.is_object()) {
        if let Some(x) = mk("7d_opus", "7d Opus", w, 604_800) {
            windows.push(x);
        }
    }
    // Model-scoped weekly windows (e.g. "Fable") arrive in the generic `limits`
    // array with kind=weekly_scoped; skip an "Opus" scoped entry that duplicates
    // the legacy seven_day_opus field.
    let has_opus = body.get("seven_day_opus").is_some_and(|v| v.is_object());
    if let Some(arr) = body.get("limits").and_then(|v| v.as_array()) {
        for e in arr {
            if e.get("kind").and_then(|v| v.as_str()) != Some("weekly_scoped") {
                continue;
            }
            let model = e.get("scope").and_then(|s| s.get("model"));
            let label = model
                .and_then(|m| m.get("display_name").and_then(|v| v.as_str()))
                .or_else(|| model.and_then(|m| m.get("id").and_then(|v| v.as_str())));
            let Some(label) = label else { continue };
            if has_opus && label.eq_ignore_ascii_case("opus") {
                continue;
            }
            let Some(util) = e.get("percent").and_then(|v| v.as_f64()) else { continue };
            let reset = e.get("resets_at").and_then(|v| v.as_str());
            windows.push(json!({
                // Prefixed like the fixed windows ("7d Opus"): a bare model name
                // in a column of "5h" / "7d" does not say what it measures.
                "key": format!("ws_{label}"), "label": format!("7d {label}"),
                "used_percent": util, "reset_at": reset, "window_seconds": 604_800,
            }));
        }
    }
    windows
}

// ── Codex ───────────────────────────────────────────────────────────────────
//
// Codex reports its rate-limit state only as `x-codex-*` headers on an accepted
// API call. Everything cheaper was tried and does not work: `codex/usage` and
// `codex/rate_limits` answer a ChatGPT bearer 403 (an HTML edge page, not JSON),
// `codex/models` answers 200 but carries no such headers, and a request the API
// rejects at validation — bad model, empty input — is answered *before* the
// rate-limit middleware runs and so carries none either. So the reading is
// banked whenever this device serves a Codex task and, failing that, bought
// with the smallest request that will be accepted.

/// How long a banked reading counts as current. Long, because refreshing it
/// costs subscription quota and the windows it describes are hours to days
/// wide; the Limits page reports the age either way.
pub(crate) const CODEX_SNAPSHOT_TTL: i64 = 10 * 60;
/// Backoff after a failed probe, so a broken upstream is not re-asked on every
/// 30-second page poll.
const CODEX_PROBE_FAIL_TTL: i64 = 5 * 60;

/// Settings key for the last quota reading taken off a provider's own headers.
pub(crate) fn quota_snapshot_key(provider: &str, account_id: &str) -> String {
    format!("quota_snapshot:{provider}:{account_id}")
}

/// How old a banked reading may be for display and operator thresholds.
/// A Claude account window confirmed exhausted with a known reset still gates
/// sales until that reset, even if the vendor is temporarily unreachable.
pub(crate) const GATE_SNAPSHOT_MAX_AGE: i64 = 3600;

/// The provider's own verdict on what this account may still sell, and when
/// the reading was taken.
///
/// Read per account and never shared across a provider's accounts, unlike
/// [`banked_quota`]: two Claude logins can be two different subscriptions, and
/// borrowing one's reading for the other would take a healthy account off the
/// market because a different one is spent.
pub(crate) async fn account_quota_gate(
    store: &LocalStore,
    provider: &str,
    account_id: &str,
    now: i64,
) -> Option<(asale_client_core::quota::QuotaGate, i64)> {
    let raw = store.get_setting(&quota_snapshot_key(provider, account_id)).await.ok().flatten()?;
    let snap: Value = serde_json::from_str(&raw).ok()?;
    let at = snap.get("at").and_then(Value::as_i64)?;
    let windows = snap.get("windows")?.as_array()?;
    let mut gate = asale_client_core::quota::gate_from_windows(windows, now)?;
    if now.saturating_sub(at) > GATE_SNAPSHOT_MAX_AGE {
        if !asale_protocol::ids::is_claude_family(provider) {
            return None;
        }
        gate.account_windows.retain(|w| w.exhausted() && w.reset_at.is_some());
        gate.model_windows.clear();
        if gate.account_windows.is_empty() {
            return None;
        }
    }
    Some((gate, at))
}

/// Bank the windows carried by a provider's response headers.
///
/// Called from the serving path (`RecordSink::observe_quota`) and from the
/// probe, so both routes leave the same record behind.
pub(crate) async fn record_quota_headers(
    store: &LocalStore,
    provider: &str,
    account_id: &str,
    headers: &BTreeMap<String, String>,
) -> bool {
    // Which headers carry a reading is the table's answer; how to read them is
    // not — Codex publishes its own `x-codex-*` shape and the conventional
    // `x-ratelimit-*` block needs its per-minute burst limits thrown away, so
    // each keeps its own parser.
    let windows = match quota_source(provider) {
        Some(asale_protocol::QuotaSource::Headers("x-codex-")) => normalize_codex_headers(headers, now_secs()),
        Some(asale_protocol::QuotaSource::Headers(_)) => normalize_ratelimit_headers(headers, now_secs()),
        _ => return false,
    };
    if provider == "codex" {
        // The plan and the windows can arrive independently. A plan-only
        // response must not erase or mark an older reading as current.
        let plan_key = format!("plan:{provider}:{account_id}");
        let plan = headers.get("x-codex-plan-type").filter(|p| !p.is_empty());
        if let Some(plan) = plan {
            let _ = store.set_setting(&plan_key, plan).await;
            let observation = json!({ "at": now_secs(), "tier": plan });
            let _ = store.set_setting(&codex_plan_header_key(account_id), &observation.to_string()).await;
        }
        if !windows.is_empty() {
            let plan = match plan {
                Some(plan) => Some(plan.clone()),
                None => store.get_setting(&plan_key).await.ok().flatten().filter(|p| !p.is_empty()),
            };
            let snap = json!({ "at": now_secs(), "windows": windows, "plan": plan });
            return store.set_setting(&quota_snapshot_key(provider, account_id), &snap.to_string()).await.is_ok();
        }
        false
    } else {
        record_quota_windows(store, provider, account_id, &Value::Array(windows)).await
    }
}

pub(crate) fn codex_plan_header_key(account_id: &str) -> String {
    format!("codex_plan_header:{account_id}")
}

/// Keep the plan received from Codex distinct from a locally imported claim.
pub(crate) async fn recent_codex_plan_header(store: &LocalStore, account_id: &str, now: i64) -> Option<String> {
    let saved = store.get_setting(&codex_plan_header_key(account_id)).await.ok()??;
    let observation: Value = serde_json::from_str(&saved).ok()?;
    let at = observation["at"].as_i64()?;
    if at <= 0 || at > now || now - at >= CODEX_SNAPSHOT_TTL {
        return None;
    }
    observation["tier"].as_str().map(str::to_owned)
}

/// Bank a reading, however it was obtained — Codex's response headers or
/// Claude's usage endpoint. What makes it worth storing is the same either way:
/// it is the provider's own number, and the next time the provider cannot be
/// reached it is the best answer left.
pub(crate) async fn record_quota_windows(store: &LocalStore, provider: &str, account_id: &str, windows: &Value) -> bool {
    if !windows.as_array().is_some_and(|a| !a.is_empty()) {
        return false;
    }
    let snap = json!({ "at": now_secs(), "windows": windows });
    store.set_setting(&quota_snapshot_key(provider, account_id), &snap.to_string()).await.is_ok()
}

/// Whether a failure reason is an upstream rate limit. These strings are built
/// by `fetch_claude_windows` a few screens down, so this reads our own output
/// rather than guessing at the upstream's wording.
fn is_rate_limited(reason: &str) -> bool {
    reason.contains("HTTP 429")
}

/// The freshest banked reading across a provider's accounts, as `(measured_at,
/// windows)`. Accounts on one subscription report the same numbers, so the
/// newest answer is the right one rather than something to merge.
async fn banked_quota(state: &AppState, provider: &str, tools: &[ToolRow]) -> Option<(i64, Value)> {
    let mut best: Option<(i64, Value)> = None;
    for tool in tools.iter().filter(|t| t.provider == provider) {
        // `continue`, not `?`: one account with nothing banked must not hide a
        // reading another account already has.
        let Some(raw) = state.store.get_setting(&quota_snapshot_key(provider, &tool.account_id)).await.ok().flatten()
        else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
        let at = v.get("at").and_then(Value::as_i64).unwrap_or(0);
        let Some(windows) = v.get("windows").filter(|w| w.as_array().is_some_and(|a| !a.is_empty())) else { continue };
        if best.as_ref().is_none_or(|(prev, _)| at > *prev) {
            best = Some((at, windows.clone()));
        }
    }
    best
}

/// Codex windows: the banked reading if it is current, else a probe.
async fn codex_windows(state: &AppState, provider: &str, tools: &[ToolRow], force: bool) -> LiveWindows {
    let now = now_secs();
    if !force {
        if let Some((at, windows)) = banked_quota(state, provider, tools).await {
            if now - at < CODEX_SNAPSHOT_TTL {
                return LiveWindows::Ok { windows, as_of: Some(at), stale_reason: None };
            }
        }
        // A probe that just failed is not retried on the next page poll.
        // `live_windows` substitutes the stale-but-real reading, if there is
        // one, for whatever this returns.
        let cache = state.limits_cache.read().await;
        if let Some((at, Err(e))) = cache.get(provider) {
            if now - at < CODEX_PROBE_FAIL_TTL {
                return LiveWindows::Failed(e.clone());
            }
        }
    }

    match probe_codex_windows(state, provider, tools).await {
        Ok(windows) => {
            state.limits_cache.write().await.remove(provider);
            LiveWindows::Ok { windows, as_of: Some(now_secs()), stale_reason: None }
        }
        Err(reason) => {
            state.limits_cache.write().await.insert(provider.to_string(), (now, Err(reason.clone())));
            LiveWindows::Failed(reason)
        }
    }
}

/// Buy one reading of Codex's rate-limit state with the smallest request the
/// backend will accept, and bank it.
///
/// The response is dropped the moment its headers land, so the stream is torn
/// down before the model has produced anything of consequence — the cost is the
/// handful of input tokens, against a window measured in millions.
async fn probe_codex_windows(state: &AppState, provider: &str, tools: &[ToolRow]) -> Result<Value, String> {
    let mut last_err: Option<String> = None;
    for tool in tools.iter().filter(|t| t.provider == provider) {
        match probe_codex_account(state, tool).await {
            Ok(windows) => return Ok(windows),
            Err(e) => last_err = Some(format!("{}: {e}", tool.account_id)),
        }
    }
    Err(last_err.unwrap_or_else(|| "no codex account to ask".into()))
}

/// The same purchase, for one named account, banked under that account's key.
///
/// Split out from the loop above because the two callers want different things
/// from a family of Codex logins: the Limits page shows one row per provider and
/// stops at the first account that answers, while the sell-side gate needs each
/// selling account's own reading — two ChatGPT logins can be two different
/// subscriptions, and one's headroom says nothing about the other's.
pub(crate) async fn probe_codex_account(state: &AppState, account: &ToolRow) -> Result<Value, String> {
    let (provider, account_id) = (account.provider.as_str(), account.account_id.as_str());
    let token = keychain::get(&keychain::token_ref(provider, account_id))
        .ok()
        .flatten()
        .ok_or_else(|| "no OAuth token in the local secret store".to_string())?;
    let chatgpt_id = state.store.get_setting(&crate::publisher::upstream_acct_key(provider, account_id))
        .await.ok().flatten().filter(|s| !s.is_empty())
        .or_else(|| asale_client_core::executor::chatgpt_account_id(&token))
        .unwrap_or_default();
    let plan = state.store.get_setting(&format!("plan:{provider}:{account_id}")).await.ok().flatten();
    let model_key = codex_probe_model_key(account_id, plan.as_deref());
    let expired_key = codex_login_expired_key(account_id);
    let http = asale_client_core::http::for_subscription(&account.sell_proxy);
    let attempt = async {
        let model = codex_probe_model(&http, state, &token, &chatgpt_id, &model_key).await?;
        fetch_codex_headers(&http, &token, &chatgpt_id, &model).await
    }.await;
    let headers = match attempt {
        Ok(h) => h,
        Err(CodexProbeError::TokenExpired) => {
            if keychain::get(&keychain::token_ref(provider, account_id)).ok().flatten().as_deref() == Some(&token) {
                let _ = state.store.set_setting(&expired_key, "1").await;
            }
            return Err("token_expired".into());
        }
        Err(CodexProbeError::Other(e)) => {
            // The entitled model set moves with each Codex release, so a
            // rejected slug means the cached pick has aged out, not that the
            // account is broken. Drop it and let the next attempt re-ask.
            if e.contains("not supported when using Codex") {
                let _ = state.store.set_setting(&model_key, "").await;
            }
            return Err(e);
        }
    };
    let _ = state.store.delete_setting(&expired_key).await;
    record_quota_headers(&state.store, provider, account_id, &headers).await;
    let windows = normalize_codex_headers(&headers, now_secs());
    if windows.is_empty() {
        return Err("response carried no x-codex-* rate-limit headers".into());
    }
    Ok(Value::Array(windows))
}

pub(crate) fn codex_login_expired_key(account_id: &str) -> String {
    format!("codex_login_expired:{account_id}")
}

enum CodexProbeError {
    TokenExpired,
    Other(String),
}

#[cfg(test)]
#[test]
fn codex_login_expiry_requires_the_upstream_error_code() {
    use discovery::codex_token_expired;
    let expired = json!({"error": {"code": "token_expired"}});
    assert!(codex_token_expired(401, &expired));
    assert!(!codex_token_expired(429, &expired));
    assert!(!codex_token_expired(401, &json!({"error": {"code": "invalid_token"}})));
    assert!(!codex_token_expired(401, &Value::Null));
}

/// A recent reading from before a plan change still gates sales, but should
/// not suppress the next probe.
pub(crate) async fn codex_snapshot_current(store: &LocalStore, provider: &str, account_id: &str, now: i64) -> bool {
    let plan = store.get_setting(&format!("plan:{provider}:{account_id}")).await.ok().flatten();
    let snap = store.get_setting(&quota_snapshot_key(provider, account_id)).await.ok().flatten()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    snap.is_some_and(|snap| codex_snapshot_matches(&snap, plan.as_deref(), now))
}

fn codex_snapshot_matches(snap: &Value, plan: Option<&str>, now: i64) -> bool {
    snap["at"].as_i64().is_some_and(|at| now - at < CODEX_SNAPSHOT_TTL)
        && snap["plan"].as_str() == plan.filter(|p| !p.is_empty())
}

fn codex_probe_model_key(account_id: &str, plan: Option<&str>) -> String {
    format!("codex:probe_model:{}:{account_id}", plan.unwrap_or_default())
}

#[cfg(test)]
#[tokio::test]
async fn codex_plan_change_rechecks_without_erasing_quota() {
    let store = LocalStore::open_memory().await.unwrap();
    let (provider, account) = ("codex", "account-a");
    let key = quota_snapshot_key(provider, account);
    let now = now_secs();
    let old = json!({"at": now, "plan": "plus", "windows": [{"used_percent": 100}]});
    store.set_setting(&key, &old.to_string()).await.unwrap();
    store.set_setting("plan:codex:account-a", "plus").await.unwrap();
    assert!(codex_snapshot_current(&store, provider, account, now).await);
    assert_eq!(recent_codex_plan_header(&store, account, now).await, None);

    let mut headers = BTreeMap::from([("x-codex-plan-type".into(), "pro".into())]);
    record_quota_headers(&store, provider, account, &headers).await;
    assert!(!codex_snapshot_current(&store, provider, account, now).await);
    assert_eq!(store.get_setting(&key).await.unwrap(), Some(old.to_string()));
    let observed_at = now_secs();
    assert_eq!(recent_codex_plan_header(&store, account, observed_at).await.as_deref(), Some("pro"));
    assert_eq!(recent_codex_plan_header(&store, "account-b", observed_at).await, None);
    assert_eq!(recent_codex_plan_header(&store, account, observed_at + CODEX_SNAPSHOT_TTL).await, None);

    headers.remove("x-codex-plan-type");
    headers.insert("x-codex-primary-used-percent".into(), "8".into());
    headers.insert("x-codex-primary-window-minutes".into(), "300".into());
    record_quota_headers(&store, provider, account, &headers).await;
    assert!(codex_snapshot_current(&store, provider, account, now_secs()).await);
    assert_ne!(codex_probe_model_key(account, Some("plus")), codex_probe_model_key(account, Some("pro")));
    assert_ne!(codex_probe_model_key(account, Some("pro")), codex_probe_model_key("account-b", Some("pro")));
}

/// A model slug this account is entitled to. The set is per-account and per
/// release, so it is asked for rather than assumed — `codex/models` is free and
/// the answer is cached until a request is refused for naming it.
async fn codex_probe_model(http: &reqwest::Client, state: &AppState, token: &str, account_id: &str, key: &str) -> Result<String, CodexProbeError> {
    if let Some(m) = state.store.get_setting(key).await.ok().flatten().filter(|s| !s.is_empty()) {
        return Ok(m);
    }
    let models = discovery::codex_servable_models(http, token, account_id).await.map_err(|e| {
        if e.is::<discovery::CodexTokenExpired>() { CodexProbeError::TokenExpired }
        else { CodexProbeError::Other(e.to_string()) }
    })?;
    let model = models.into_iter().next().ok_or_else(|| CodexProbeError::Other("this account is not entitled to the Codex surface".into()))?;
    let _ = state.store.set_setting(key, &model).await;
    Ok(model)
}

/// One accepted Codex call, kept only for its headers.
async fn fetch_codex_headers(
    http: &reqwest::Client,
    token: &str,
    account_id: &str,
    model: &str,
) -> Result<BTreeMap<String, String>, CodexProbeError> {
    let body = json!({
        "model": model,
        "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "." }] }],
        "stream": true,
        "store": false,
        "instructions": "Reply with a single period.",
        "reasoning": { "effort": "low" },
    });
    let mut req = http
        .post("https://chatgpt.com/backend-api/codex/responses")
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .header("openai-beta", "responses=experimental")
        .header("originator", "codex_cli_rs")
        .header("user-agent", asale_client_core::executor::codex_user_agent())
        .header("session_id", uuid::Uuid::new_v4().to_string())
        .header("authorization", format!("Bearer {token}"))
        .json(&body)
        .timeout(std::time::Duration::from_secs(20));
    if !account_id.is_empty() {
        req = req.header("chatgpt-account-id", account_id);
    }
    let resp = req.send().await.map_err(|e| CodexProbeError::Other(format!("request to chatgpt.com failed: {e}")))?;
    let status = resp.status();
    let headers = asale_client_core::executor::quota_headers("codex", resp.headers());
    if !status.is_success() {
        // A 429 *is* a reading. The refusal carries the same `x-codex-*`
        // headers an accepted call would, and "spent, back at 14:20" is exactly
        // what was being asked for — treating it as a failed probe would leave
        // the one account that most needs a fresh number stuck on the local
        // estimate, which thinks the window is free. Any other status is just a
        // failure.
        if status.as_u16() == 429 && headers.contains_key("x-codex-primary-used-percent") {
            return Ok(headers);
        }
        let body = resp.text().await.unwrap_or_default();
        let detail: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if discovery::codex_token_expired(status.as_u16(), &detail) {
            return Err(CodexProbeError::TokenExpired);
        }
        let msg = detail
            .pointer("/detail")
            .or_else(|| detail.pointer("/error/message"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| body.trim())
            .chars()
            .take(200)
            .collect::<String>();
        return Err(CodexProbeError::Other(format!("HTTP {status} {msg}")));
    }
    // Headers in hand; dropping the response aborts the stream before the model
    // gets far enough to cost anything worth counting.
    drop(resp);
    Ok(headers)
}

/// Map Codex's `x-codex-*` headers onto our LimitWindow shape.
///
/// Codex names its windows by ordinal — "primary" and "secondary" — not by
/// duration, and which is which moves with the plan and the active limit: a
/// Plus account on the premium limit reports its 7-day window as the primary
/// and leaves the secondary unset. So the label has to be derived from
/// `window-minutes`, and a slot reporting zero minutes is one the account does
/// not have rather than a window sitting at 0%.
///
/// # Named limits
///
/// Beside the account-wide pair, the backend reports a *named* block per model
/// family that meters on its own — the same shape under an internal codename,
/// with the family it belongs to spelled out in `-limit-name`:
///
/// ```text
/// x-codex-bengalfox-primary-window-minutes: 300
/// x-codex-bengalfox-secondary-window-minutes: 10080
/// x-codex-bengalfox-limit-name: GPT-5.3-Codex-Spark
/// ```
///
/// These are exactly what [`asale_client_core::quota::ScopeBlock`] exists for —
/// Anthropic's own per-model weekly windows arrive as `ws_Fable` and take Opus
/// off the market while the rest of the subscription keeps selling — so they are
/// emitted under the same `ws_<name>` key and the gate handles both the same
/// way. Reading only the account-wide pair is what left a spent model-scoped
/// window invisible: the lane stayed on the market and every buyer reaching it
/// paid for a 429 (2026-09-07, when `gpt-5.3-codex-spark` first became
/// sellable).
///
/// One row per named limit, not two: the block's windows are both constraints
/// on the same family, so the tighter one is the one worth reporting, and a
/// single key keeps the Limits page's list unambiguous.
pub fn normalize_codex_headers(h: &BTreeMap<String, String>, now: i64) -> Vec<Value> {
    let mut out = block_windows(h, "x-codex-", now, |secs| window_label(secs));
    for (prefix, name) in named_limits(h) {
        // Tightest by utilisation; on a tie the longer window, because that is
        // the one that comes back last and so the one still binding.
        let tightest = block_windows(h, &prefix, now, |secs| format!("{} {name}", window_label(secs)))
            .into_iter()
            .max_by(|a, b| {
                let pct = |w: &Value| w["used_percent"].as_f64().unwrap_or(0.0);
                let secs = |w: &Value| w["window_seconds"].as_i64().unwrap_or(0);
                pct(a).total_cmp(&pct(b)).then(secs(a).cmp(&secs(b)))
            });
        if let Some(mut w) = tightest {
            w["key"] = json!(format!("ws_{name}"));
            out.push(w);
        }
    }
    out
}

/// The `x-codex-<codename>-` prefixes that carry a named limit, each with the
/// model family it meters. The codename is OpenAI's own and moves with the
/// model; `-limit-name` is the half that means anything to us.
fn named_limits(h: &BTreeMap<String, String>) -> Vec<(String, String)> {
    h.iter()
        .filter_map(|(k, v)| {
            let prefix = k.strip_suffix("limit-name")?;
            // `x-codex-limit-name` (were it ever sent) names no block of its
            // own — only a codename-bearing prefix does.
            (prefix.len() > "x-codex-".len() && prefix.starts_with("x-codex-") && !v.trim().is_empty())
                .then(|| (prefix.to_string(), v.trim().to_string()))
        })
        .collect()
}

/// The primary/secondary pair under one prefix, account-wide or named.
fn block_windows(
    h: &BTreeMap<String, String>,
    prefix: &str,
    now: i64,
    label: impl Fn(i64) -> String,
) -> Vec<Value> {
    let num = |k: String| -> Option<f64> { h.get(&k)?.parse::<f64>().ok() };
    let mut out = Vec::new();
    for slot in ["primary", "secondary"] {
        let minutes = num(format!("{prefix}{slot}-window-minutes")).unwrap_or(0.0);
        if minutes <= 0.0 {
            continue;
        }
        let Some(pct) = num(format!("{prefix}{slot}-used-percent")) else { continue };
        let seconds = (minutes * 60.0) as i64;
        // The absolute reset first: `reset-after-seconds` is only meaningful
        // beside the instant it was read, which a banked snapshot no longer is.
        let reset_at = num(format!("{prefix}{slot}-reset-at"))
            .map(|v| v as i64)
            .filter(|v| *v > 0)
            .or_else(|| num(format!("{prefix}{slot}-reset-after-seconds")).map(|v| now + v as i64));
        let label = label(seconds);
        out.push(json!({
            "key": label, "label": label,
            "used_percent": pct.clamp(0.0, 100.0),
            "reset_at": reset_at, "window_seconds": seconds,
        }));
    }
    out
}

/// A window's duration is the only name Codex gives it. Render it the way the
/// fixed Claude windows are labelled ("5h", "7d"), so one column reads the same
/// whichever provider filled it.
fn window_label(seconds: i64) -> String {
    if seconds % 86_400 == 0 {
        format!("{}d", seconds / 86_400)
    } else if seconds % 3_600 == 0 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}m", (seconds / 60).max(1))
    }
}

// ── Gemini (Code Assist) ────────────────────────────────────────────────────
//
// The Gemini login this client performs is gemini-cli's own installed-app
// OAuth, which means the subscription behind it is Code Assist — and Code
// Assist answers `:retrieveUserQuota` with the very buckets gemini-cli's quota
// display reads. It spends no model quota, so it is polled on a timer like
// Claude's rather than bought like Codex's.
//
// The call is addressed to a project, which `:loadCodeAssist` is what answers
// with: a Google-managed one on the free tier, the operator's own on a paid
// one. That value is stable for months, so it is resolved once per account and
// remembered — re-asking every poll would double the request count for a string
// that only changes when somebody moves projects.

/// Code Assist's private API, the surface gemini-cli itself calls.
const CODE_ASSIST: &str = "https://cloudcode-pa.googleapis.com/v1internal";

/// Settings key holding the resolved Code Assist project for an account.
fn gemini_project_key(account_id: &str) -> String {
    format!("gemini_project:{account_id}")
}

/// One Code Assist call. The methods are `:`-suffixed RPC names, not paths.
async fn code_assist_post(http: &reqwest::Client, token: &str, method: &str, body: Value) -> R<Value> {
    let resp = http
        .post(format!("{CODE_ASSIST}:{method}"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("user-agent", "gemini-cli/1.0")
        .json(&body)
        .timeout(std::time::Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| {
            cmd_err!(
                "errors.usage.upstreamUnreachable",
                format!("request to cloudcode-pa.googleapis.com failed: {e}"),
                detail = e.to_string()
            )
        })?;
    let status = resp.status();
    if !status.is_success() {
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let msg = body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect::<String>();
        return Err(cmd_err!(
            "errors.usage.upstreamStatus",
            format!("HTTP {status} {msg}"),
            status = status.as_u16(),
            detail = msg
        ));
    }
    resp.json().await.map_err(|e| {
        cmd_err!("errors.usage.unreadable", format!("unreadable {method} response: {e}"), detail = e.to_string())
    })
}

/// The Code Assist project this account is onboarded onto, resolved once.
///
/// Banks the tier on the way past. Gemini's OAuth exchange carries no plan
/// either — the same gap that sized every Claude login as the lowest paid tier
/// — and `loadCodeAssist` is the one call that names it, so reading it here
/// costs nothing and re-sizes the account's declared capacity.
async fn gemini_project(http: &reqwest::Client, state: &AppState, account_id: &str, token: &str) -> R<String> {
    let key = gemini_project_key(account_id);
    if let Some(p) = state.store.get_setting(&key).await.ok().flatten().filter(|s| !s.is_empty()) {
        return Ok(p);
    }
    let body = gemini_account_profile(http, token).await?;
    // The paid tier's name is the one that says "Pro" or "Ultra"; the current
    // tier's id is the fallback used to size existing sellers' quota windows.
    let plan = body
        .pointer("/paidTier/name")
        .or_else(|| body.pointer("/currentTier/name"))
        .or_else(|| body.pointer("/currentTier/id"))
        .and_then(Value::as_str);
    if let Some(plan) = plan.filter(|s| !s.is_empty()) {
        let _ = state.store.set_setting(&format!("plan:gemini:{account_id}"), plan).await;
    }
    let project = body
        .get("cloudaicompanionProject")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            cmd_err!("errors.usage.noWindows", "loadCodeAssist named no Code Assist project for this account")
        })?
        .to_string();
    let _ = state.store.set_setting(&key, &project).await;
    Ok(project)
}

pub(crate) async fn gemini_account_profile(http: &reqwest::Client, token: &str) -> R<Value> {
    code_assist_post(
        http,
        token,
        "loadCodeAssist",
        json!({ "metadata": { "ideType": "IDE_UNSPECIFIED", "platform": "PLATFORM_UNSPECIFIED", "pluginType": "GEMINI" } }),
    )
    .await
}

/// Fetch + normalize Gemini's Code Assist quota buckets.
///
/// A project that has gone stale (the account moved, the managed project was
/// re-issued) surfaces as a failure on the second call rather than the first,
/// so the cached value is dropped on any failure there and the next poll
/// re-resolves it. Cheaper than validating it every time, and self-healing.
async fn fetch_gemini_windows(http: &reqwest::Client, state: &AppState, account_id: &str, token: &str) -> R<Vec<Value>> {
    let project = gemini_project(http, state, account_id, token).await?;
    let body = match code_assist_post(http, token, "retrieveUserQuota", json!({ "project": project })).await {
        Ok(b) => b,
        Err(e) => {
            let _ = state.store.set_setting(&gemini_project_key(account_id), "").await;
            return Err(e);
        }
    };
    let windows = normalize_gemini_buckets(&body);
    if windows.is_empty() {
        Err(cmd_err!("errors.usage.noWindows", "retrieveUserQuota returned no quota buckets"))
    } else {
        Ok(windows)
    }
}

/// Map `retrieveUserQuota`'s buckets onto our LimitWindow shape.
///
/// Code Assist reports headroom as a *remaining* fraction, and per model: one
/// bucket for Pro, one for Flash, and so on. That maps onto the scoped windows
/// Anthropic uses for Opus — a spent Pro bucket must take Pro off the market
/// and leave Flash selling — so a bucket naming a model becomes `ws_<model>`.
///
/// A synthetic account-wide window is added when every bucket is model-scoped,
/// which is the usual answer. Without one the gate has nothing that applies to
/// the whole subscription and falls back to the local estimate, which is the
/// reading this whole path exists to replace. It takes the *most generous*
/// bucket: an account whose Pro quota is gone still has Flash to sell, and only
/// when the last bucket empties is the subscription really spent.
pub fn normalize_gemini_buckets(body: &Value) -> Vec<Value> {
    let Some(buckets) = body.get("buckets").and_then(Value::as_array) else { return Vec::new() };
    let mut out = Vec::new();
    let mut account_wide = false;
    let mut freest: Option<(f64, Option<Value>)> = None;
    for b in buckets {
        // `remainingFraction` is the field gemini-cli's own display reads; the
        // amount beside it is a count whose denominator is not published, so it
        // cannot be turned into a percentage on its own.
        let Some(free) = b.get("remainingFraction").and_then(Value::as_f64) else { continue };
        let used = ((1.0 - free) * 100.0).clamp(0.0, 100.0);
        let reset = b.get("resetTime").cloned().filter(|v| !v.is_null());
        // Code Assist's individual quotas roll over daily; the reset instant is
        // published but its window length is not, and the UI needs one to draw
        // a pace marker against.
        let seconds = 86_400;
        match b.get("modelId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(model) => {
                if freest.as_ref().is_none_or(|(prev, _)| free > *prev) {
                    freest = Some((free, reset.clone()));
                }
                out.push(json!({
                    "key": format!("ws_{model}"), "label": format!("1d {model}"),
                    "used_percent": used, "reset_at": reset, "window_seconds": seconds,
                }));
            }
            None => {
                account_wide = true;
                out.push(json!({
                    "key": window_label(seconds), "label": window_label(seconds),
                    "used_percent": used, "reset_at": reset, "window_seconds": seconds,
                }));
            }
        }
    }
    if !account_wide {
        if let Some((free, reset)) = freest {
            out.push(json!({
                "key": window_label(86_400), "label": window_label(86_400),
                "used_percent": ((1.0 - free) * 100.0).clamp(0.0, 100.0),
                "reset_at": reset, "window_seconds": 86_400,
            }));
        }
    }
    out
}

// ── Kimi Code ───────────────────────────────────────────────────────────────
//
// Kimi Code publishes `coding/v1/usages` — the numbers `kimi-cli`'s own
// `/usage` command prints — and reading it costs no quota, so it is polled.
//
// Its windows are counted in *requests* rather than tokens, which the gate
// handles because it works in fractions of a window and never in absolute
// headroom: "62% of the 5h window is gone" decides exactly as well whether this
// account should keep selling, whatever the unit behind it.

/// Fetch + normalize Kimi Code's usage windows.
async fn fetch_kimi_windows(http: &reqwest::Client, token: &str) -> R<Vec<Value>> {
    // `/usages` is the current spelling; older deployments answer `/usage` and
    // 404 the plural. Only a 404 falls through to the singular — a 401 means
    // the credential is wrong at both spellings, and asking twice would double
    // the traffic of every poll on an account that is simply logged out.
    let body = match kimi_usage_body(http, token, "https://api.kimi.com/coding/v1/usages").await {
        Ok(body) => body,
        Err(e) if e.message.contains("HTTP 404") => {
            kimi_usage_body(http, token, "https://api.kimi.com/coding/v1/usage").await?
        }
        Err(e) => return Err(e),
    };
    let windows = normalize_kimi_usage(&body);
    if windows.is_empty() {
        Err(cmd_err!("errors.usage.noWindows", "the usage endpoint returned no rate-limit windows"))
    } else {
        Ok(windows)
    }
}

async fn kimi_usage_body(http: &reqwest::Client, token: &str, url: &str) -> R<Value> {
    let resp = http
        .get(url)
        .header("authorization", format!("Bearer {token}"))
        .header("accept", "application/json")
        .header("user-agent", "kimi-cli/1.0")
        .timeout(std::time::Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| {
            cmd_err!(
                "errors.usage.upstreamUnreachable",
                format!("request to api.kimi.com failed: {e}"),
                detail = e.to_string()
            )
        })?;
    let status = resp.status();
    if !status.is_success() {
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let msg = body
            .pointer("/error/message")
            .or_else(|| body.pointer("/message"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect::<String>();
        return Err(cmd_err!(
            "errors.usage.upstreamStatus",
            format!("HTTP {status} {msg}"),
            status = status.as_u16(),
            detail = msg
        ));
    }
    resp.json().await.map_err(|e| {
        cmd_err!("errors.usage.unreadable", format!("unreadable usage response: {e}"), detail = e.to_string())
    })
}

/// Map a Kimi Code usage body onto our LimitWindow shape.
///
/// Two shapes are in the wild and the endpoint answers whichever its deployment
/// speaks, so both are read:
///
///   * `{"data":[{"model_name":"all","used":..,"limit":..,"resetTime":..}]}` —
///     one row per scope, `all` being the subscription-wide one.
///   * `{"usage":{..},"limits":[{"window":{"duration":5,"timeUnit":"HOUR"},
///     "detail":{"used":..,"limit":..}}]}` — a summary plus one row per window.
///
/// Everything either shape can be missing is: a row with no limit to divide by
/// is dropped rather than reported as 0%, which would read as a free window.
pub fn normalize_kimi_usage(body: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let mut push = |key: String, label: String, used: f64, limit: f64, reset: Option<Value>, secs: i64| {
        if limit <= 0.0 {
            return;
        }
        out.push(json!({
            "key": key, "label": label,
            "used_percent": (used / limit * 100.0).clamp(0.0, 100.0),
            "reset_at": reset, "window_seconds": secs,
        }));
    };
    // `used` is not always sent; `limit - remaining` is the same number.
    let used_of = |v: &Value| -> Option<f64> {
        let limit = num_field(v, &["limit", "limit_amount", "total", "totalQueries"]);
        let used = num_field(v, &["used", "used_amount", "usage"]).or_else(|| {
            let remaining = num_field(v, &["remaining", "remainingQueries", "remaining_amount"])?;
            Some(limit? - remaining)
        })?;
        Some(used)
    };

    if let Some(rows) = body.get("data").and_then(Value::as_array) {
        for row in rows {
            let Some(limit) = num_field(row, &["limit", "limit_amount", "total", "totalQueries"]) else { continue };
            let Some(used) = used_of(row) else { continue };
            let secs = kimi_window_seconds(row).unwrap_or(604_800);
            let reset = kimi_reset(row);
            match row.get("model_name").and_then(Value::as_str) {
                // The subscription-wide row. Everything else is one model's own
                // allowance, which is a scope block rather than a gate.
                Some("all") | None => push(window_label(secs), window_label(secs), used, limit, reset, secs),
                Some(model) => {
                    push(format!("ws_{model}"), format!("{} {model}", window_label(secs)), used, limit, reset, secs)
                }
            }
        }
    }
    if let Some(rows) = body.get("limits").and_then(Value::as_array) {
        for row in rows {
            let detail = row.get("detail").filter(|v| v.is_object()).unwrap_or(row);
            let Some(limit) = num_field(detail, &["limit", "limit_amount", "total", "totalQueries"]) else { continue };
            let Some(used) = used_of(detail) else { continue };
            let secs = kimi_window_seconds(row.get("window").unwrap_or(row)).unwrap_or(18_000);
            push(window_label(secs), window_label(secs), used, limit, kimi_reset(detail).or_else(|| kimi_reset(row)), secs);
        }
    }
    out
}

/// First of `names` that holds a number, however the vendor spelled it — some
/// deployments send these as strings.
fn num_field(v: &Value, names: &[&str]) -> Option<f64> {
    names.iter().find_map(|n| match v.get(*n) {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    })
}

/// A Kimi window's length, from the `duration` + `timeUnit` pair its limit rows
/// carry.
fn kimi_window_seconds(v: &Value) -> Option<i64> {
    let duration = num_field(v, &["duration", "window_duration"])? as i64;
    if duration <= 0 {
        return None;
    }
    let unit = v
        .get("timeUnit")
        .or_else(|| v.get("time_unit"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_uppercase();
    let per = if unit.contains("MINUTE") {
        60
    } else if unit.contains("HOUR") {
        3_600
    } else if unit.contains("DAY") {
        86_400
    } else if unit.contains("WEEK") {
        604_800
    } else if unit.contains("MONTH") {
        30 * 86_400
    } else if unit.contains("SECOND") {
        1
    } else {
        return None;
    };
    Some(duration * per)
}

/// A Kimi reset instant, as an absolute value our window shape can carry —
/// either the timestamp the row states or the offset it counts down.
fn kimi_reset(v: &Value) -> Option<Value> {
    if let Some(t) = v.get("resetTime").or_else(|| v.get("reset_at")).or_else(|| v.get("reset_time")) {
        if !t.is_null() {
            return Some(t.clone());
        }
    }
    let secs = num_field(v, &["reset_in", "resetIn", "reset_after_seconds"])?;
    Some(json!(now_secs() + secs as i64))
}

// ── OpenAI-style rate-limit headers (xAI) ───────────────────────────────────

/// Below this, a window is a burst limit rather than a subscription window.
///
/// The `x-ratelimit-*` block covers both: the same three header names describe
/// "60 requests a minute" and "your weekly allowance", and only the reset
/// horizon separates them. Reading a per-minute limit as a subscription window
/// would take an account off the market for being *busy*, which is the opposite
/// of what the gate is for — so short windows are reported to nobody.
const BURST_WINDOW_SECS: i64 = 15 * 60;

/// Map an OpenAI-style `x-ratelimit-*` block onto our LimitWindow shape.
///
/// Both dimensions are kept where both are sent: requests and tokens run out
/// independently, and the gate takes whichever is tighter.
pub fn normalize_ratelimit_headers(h: &BTreeMap<String, String>, now: i64) -> Vec<Value> {
    let mut out = Vec::new();
    for dim in ["requests", "tokens"] {
        let num = |k: String| -> Option<f64> { h.get(&k)?.parse::<f64>().ok() };
        let Some(limit) = num(format!("x-ratelimit-limit-{dim}")) else { continue };
        let Some(remaining) = num(format!("x-ratelimit-remaining-{dim}")) else { continue };
        if limit <= 0.0 {
            continue;
        }
        let Some(reset_at) = h.get(&format!("x-ratelimit-reset-{dim}")).and_then(|s| parse_reset_field(s, now)) else {
            continue;
        };
        let horizon = reset_at - now;
        if horizon < BURST_WINDOW_SECS {
            continue;
        }
        let seconds = window_from_horizon(horizon);
        out.push(json!({
            // Keyed by duration like every other provider's account-wide window
            // — the two dimensions usually share a reset, so they usually share
            // a key, and the gate takes whichever of them is tighter. The label
            // is what tells them apart on the page.
            "key": window_label(seconds), "label": format!("{} {dim}", window_label(seconds)),
            "used_percent": ((limit - remaining) / limit * 100.0).clamp(0.0, 100.0),
            "reset_at": reset_at, "window_seconds": seconds,
        }));
    }
    out
}

/// The window a reset horizon most likely belongs to.
///
/// The header block says when the allowance comes back, never how wide it is —
/// a weekly pool read on a Wednesday reports three days. Naming the window
/// after that would relabel the same window every hour, so the horizon is
/// rounded up onto the ladder of durations vendors actually use. It is an
/// inference and only the *label* and the pace marker rest on it; the
/// utilisation and the reset instant either side of it are the vendor's own.
fn window_from_horizon(horizon: i64) -> i64 {
    const LADDER: [i64; 5] = [3_600, 18_000, 86_400, 604_800, 30 * 86_400];
    LADDER.into_iter().find(|w| *w >= horizon).unwrap_or(30 * 86_400)
}

/// An `x-ratelimit-reset-*` value as an absolute instant.
///
/// Three spellings are in circulation and they are not distinguishable by
/// anything but magnitude and suffix: a unix timestamp, a bare number of
/// seconds from now, and OpenAI's duration string (`6m0s`, `1h30m`, `250ms`).
fn parse_reset_field(raw: &str, now: i64) -> Option<i64> {
    let s = raw.trim();
    if let Ok(n) = s.parse::<f64>() {
        let n = n as i64;
        // A plain number is a unix instant if it lands anywhere near now, and a
        // relative offset otherwise. Nothing sends a window a decade wide.
        return Some(if n > now / 2 { n } else { now + n });
    }
    let mut total = 0f64;
    let mut num = String::new();
    let mut unit = String::new();
    let flush = |num: &mut String, unit: &mut String, total: &mut f64| -> bool {
        if num.is_empty() {
            return unit.is_empty();
        }
        let Ok(v) = num.parse::<f64>() else { return false };
        let per = match unit.as_str() {
            "ms" => 0.001,
            "s" | "" => 1.0,
            "m" => 60.0,
            "h" => 3_600.0,
            "d" => 86_400.0,
            _ => return false,
        };
        *total += v * per;
        num.clear();
        unit.clear();
        true
    };
    for c in s.chars() {
        if c.is_ascii_digit() || c == '.' {
            if !unit.is_empty() && !flush(&mut num, &mut unit, &mut total) {
                return None;
            }
            num.push(c);
        } else if c.is_ascii_alphabetic() {
            unit.push(c.to_ascii_lowercase());
        } else {
            return None;
        }
    }
    if !flush(&mut num, &mut unit, &mut total) || total <= 0.0 {
        return None;
    }
    Some(now + total.round() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real `/me/usage?role=provider` body, as the server writes it. The
    /// earnings live under `total_amount` — reading any other name gives back
    /// the 0.00 this whole path exists to stop showing.
    #[test]
    fn the_sell_headline_reads_the_ledgers_own_field_names() {
        let body = json!({
            "period": "all", "scope": "sold",
            "total_tokens": 18_062_379_i64,
            "total_amount": 32_991_046_i64,
            "conversations": 2562,
            "models": [], "daily": [], "heatmap": [],
            "stats": { "d7": 0, "d30": 0, "avg": 0, "active_days": 1, "first_day": "2026-08-01" },
        });
        assert_eq!(
            sold_bucket(&body),
            json!({ "tokens": 18_062_379_i64, "amount_usdt": 32_991_046_i64, "count": 2562 })
        );
    }

    /// An account that has never sold anything answers with zeros, not with
    /// missing fields — and a body that is missing them anyway must read as
    /// zero rather than panic.
    #[test]
    fn a_body_without_the_fields_reads_as_zero() {
        assert_eq!(
            sold_bucket(&json!({})),
            json!({ "tokens": 0, "amount_usdt": 0, "count": 0 })
        );
    }

    /// Shape of a real `oauth/usage` body: two fixed windows plus a model-scoped
    /// weekly one in the generic `limits` array.
    #[test]
    fn normalizes_fixed_and_model_scoped_windows() {
        let body = json!({
            "five_hour": { "utilization": 0.0, "resets_at": "2026-07-26T15:00:00Z" },
            "seven_day": { "utilization": 49.0, "resets_at": "2026-07-30T10:00:00Z" },
            "limits": [
                { "kind": "weekly", "percent": 12.0 },
                {
                    "kind": "weekly_scoped", "percent": 29.0, "resets_at": "2026-07-30T10:00:00Z",
                    "scope": { "model": { "id": "fable", "display_name": "Fable" } }
                }
            ]
        });
        let w = normalize_claude_windows(&body);
        let labels: Vec<&str> = w.iter().map(|x| x["label"].as_str().unwrap()).collect();
        assert_eq!(labels, ["5h", "7d", "7d Fable"]);
        assert_eq!(w[2]["key"], "ws_Fable");
        assert_eq!(w[2]["used_percent"], 29.0);
        assert_eq!(w[2]["window_seconds"], 604_800);
    }

    /// The legacy `seven_day_opus` field and a scoped "Opus" entry are the same
    /// window; surfacing both would double-count it in the list.
    #[test]
    fn drops_scoped_opus_duplicate() {
        let body = json!({
            "seven_day_opus": { "utilization": 3.0, "resets_at": "2026-07-30T10:00:00Z" },
            "limits": [{
                "kind": "weekly_scoped", "percent": 3.0,
                "scope": { "model": { "display_name": "Opus" } }
            }]
        });
        let labels: Vec<String> = normalize_claude_windows(&body)
            .iter()
            .map(|x| x["label"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(labels, ["7d Opus"]);
    }

    /// An error body must not read as "0% used": no windows means the caller
    /// falls back and labels the result an estimate.
    #[test]
    fn error_body_yields_no_windows() {
        let body = json!({ "error": { "type": "forbidden", "message": "Request not allowed" } });
        assert!(normalize_claude_windows(&body).is_empty());
    }

    /// A 429 must be told apart from other failures: it backs off for minutes
    /// rather than seconds, because re-asking cannot succeed and only spends
    /// more of the budget the endpoint shares with Claude Code.
    #[test]
    fn a_rate_limit_is_distinguished_from_other_failures() {
        assert!(is_rate_limited("ohyear09@gmail.com: HTTP 429 Rate limited. Please try again later."));
        assert!(is_rate_limited("acct: HTTP 429 Too Many Requests"));
        assert!(!is_rate_limited("acct: HTTP 403 Request not allowed (region-blocked upstream)"));
        assert!(!is_rate_limited("acct: request to api.anthropic.com failed: timed out"));
        assert!(!is_rate_limited("acct: no OAuth token in the local secret store"));
    }

    fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// 2026-08-17T07:24:19Z — before every reset instant used below, so a
    /// window is never skipped for having already rolled over.
    const NOW: i64 = 1_786_951_459;

    /// A real Plus account's header block: the primary window is the weekly
    /// one and the secondary is unset. Labelling the pair "5h" and "24h" — what
    /// the served-vs-cap estimate reports — would have named both wrong.
    #[test]
    fn codex_windows_are_named_by_their_own_duration() {
        let w = normalize_codex_headers(
            &headers(&[
                ("x-codex-plan-type", "plus"),
                ("x-codex-active-limit", "premium"),
                ("x-codex-primary-used-percent", "9"),
                ("x-codex-primary-window-minutes", "10080"),
                ("x-codex-primary-reset-at", "1786430385"),
                ("x-codex-primary-reset-after-seconds", "430172"),
                ("x-codex-secondary-used-percent", "0"),
                ("x-codex-secondary-window-minutes", "0"),
                ("x-codex-secondary-reset-at", ""),
            ]),
            1_786_000_213,
        );
        assert_eq!(w.len(), 1, "the secondary slot is unset, not a window at 0%");
        assert_eq!(w[0]["label"], "7d");
        assert_eq!(w[0]["used_percent"], 9.0);
        assert_eq!(w[0]["window_seconds"], 604_800);
        assert_eq!(w[0]["reset_at"], 1_786_430_385_i64);
    }

    /// Both slots in use, and only the relative reset available — the shape a
    /// 5h + weekly plan reports.
    #[test]
    fn codex_falls_back_to_the_relative_reset() {
        let w = normalize_codex_headers(
            &headers(&[
                ("x-codex-primary-used-percent", "42.5"),
                ("x-codex-primary-window-minutes", "300"),
                ("x-codex-primary-reset-after-seconds", "600"),
                ("x-codex-secondary-used-percent", "7"),
                ("x-codex-secondary-window-minutes", "10080"),
                ("x-codex-secondary-reset-after-seconds", "86400"),
            ]),
            1_000,
        );
        let labels: Vec<&str> = w.iter().map(|x| x["label"].as_str().unwrap()).collect();
        assert_eq!(labels, ["5h", "7d"]);
        assert_eq!(w[0]["used_percent"], 42.5);
        assert_eq!(w[0]["reset_at"], 1_600_i64);
        assert_eq!(w[1]["reset_at"], 87_400_i64);
    }

    /// A response with no `x-codex-*` block at all — what a 400 rejected before
    /// the rate-limit middleware looks like. It must not read as "0% used".
    #[test]
    fn codex_headerless_response_yields_no_windows() {
        assert!(normalize_codex_headers(&headers(&[("content-type", "application/json")]), 0).is_empty());
    }

    /// Captured from a live Pro account on 2026-09-07, the day the account-wide
    /// 5h window went away: the only account-wide window left is the weekly one,
    /// and the 5h limit now belongs to one model family under a codename. Read
    /// as the ordinal pair alone, that family's window is invisible — which is
    /// how a spent `gpt-5.3-codex-spark` lane stayed on the market.
    #[test]
    fn a_named_limit_becomes_a_model_scoped_window() {
        let w = normalize_codex_headers(
            &headers(&[
                ("x-codex-plan-type", "pro"),
                ("x-codex-primary-used-percent", "1"),
                ("x-codex-primary-window-minutes", "10080"),
                ("x-codex-primary-reset-at", "1789380800"),
                ("x-codex-secondary-used-percent", "0"),
                ("x-codex-secondary-window-minutes", "0"),
                ("x-codex-bengalfox-primary-used-percent", "100"),
                ("x-codex-bengalfox-primary-window-minutes", "300"),
                ("x-codex-bengalfox-primary-reset-at", "1788795746"),
                ("x-codex-bengalfox-secondary-used-percent", "12"),
                ("x-codex-bengalfox-secondary-window-minutes", "10080"),
                ("x-codex-bengalfox-secondary-reset-at", "1789382546"),
                ("x-codex-bengalfox-limit-name", "GPT-5.3-Codex-Spark"),
            ]),
            NOW,
        );
        let keys: Vec<&str> = w.iter().map(|x| x["key"].as_str().unwrap()).collect();
        assert_eq!(keys, ["7d", "ws_GPT-5.3-Codex-Spark"], "one row per named limit, beside the account-wide one");
        assert_eq!(w[1]["label"], "5h GPT-5.3-Codex-Spark", "the tighter of the block's two windows");
        assert_eq!(w[1]["used_percent"], 100.0);

        // And the gate reads it as a block on that family alone.
        let gate = gate_of(&w, NOW).expect("the account-wide window still decides headroom");
        assert!(!gate.exhausted(), "the subscription is at 1%, not spent");
        let block = gate.model_windows.iter().find(|w| w.exhausted() && w.matches_model("codex", "gpt-5.3-codex-spark")).expect("the spent family is blocked");
        assert_eq!(block.reset_at, Some(1_788_795_746));
        assert!(!gate.model_windows.iter().any(|w| w.exhausted() && w.matches_model("codex", "gpt-6-astra")), "one family's window is not another's");
    }

    /// A named limit that is not spent must not block anything — the block list
    /// is for windows the vendor says are finished, and a family at 40% is
    /// selling.
    #[test]
    fn a_named_limit_with_room_blocks_nothing() {
        let w = normalize_codex_headers(
            &headers(&[
                ("x-codex-primary-used-percent", "1"),
                ("x-codex-primary-window-minutes", "10080"),
                ("x-codex-primary-reset-after-seconds", "600"),
                ("x-codex-bengalfox-primary-used-percent", "40"),
                ("x-codex-bengalfox-primary-window-minutes", "300"),
                ("x-codex-bengalfox-primary-reset-after-seconds", "600"),
                ("x-codex-bengalfox-limit-name", "GPT-5.3-Codex-Spark"),
            ]),
            NOW,
        );
        let gate = gate_of(&w, NOW).expect("gate");
        assert!(!gate.model_windows.iter().any(|w| w.exhausted() && w.matches_model("codex", "gpt-5.3-codex-spark")));
    }

    /// Whether the gate can read a window at all is decided by its key, so a
    /// normaliser that spells one wrong produces numbers the Limits page shows
    /// and the gate silently ignores. Every provider's account-wide key has to
    /// survive the round trip into [`asale_client_core::quota`].
    fn gate_of(windows: &[Value], now: i64) -> Option<asale_client_core::quota::QuotaGate> {
        asale_client_core::quota::gate_from_windows(windows, now)
    }

    /// Code Assist reports headroom as a *remaining* fraction, per model. The
    /// per-model buckets are scope blocks, and the account-wide window the gate
    /// needs is synthesised from the roomiest of them — an account whose Pro
    /// quota is spent can still sell Flash.
    #[test]
    fn gemini_buckets_become_scoped_windows_plus_one_account_wide() {
        let body = json!({ "buckets": [
            { "modelId": "gemini-3-pro", "remainingFraction": 0.0, "resetTime": "2026-08-18T00:00:00Z" },
            { "modelId": "gemini-3-flash", "remainingFraction": 0.75, "resetTime": "2026-08-18T00:00:00Z" },
        ]});
        let w = normalize_gemini_buckets(&body);
        let keys: Vec<&str> = w.iter().map(|x| x["key"].as_str().unwrap()).collect();
        assert_eq!(keys, ["ws_gemini-3-pro", "ws_gemini-3-flash", "1d"]);
        assert_eq!(w[0]["used_percent"], 100.0);
        assert_eq!(w[1]["used_percent"], 25.0);

        let gate = gate_of(&w, NOW).expect("the synthetic account-wide window feeds the gate");
        assert!(!gate.exhausted(), "Flash is still sellable");
        assert_eq!(gate.account_window().unwrap().used_percent, 25.0);
        // Pro is spent, and only Pro.
        assert!(gate.model_windows.iter().any(|w| w.exhausted() && w.matches_model("gemini", "gemini-3-pro")));
        assert!(!gate.model_windows.iter().any(|w| w.exhausted() && w.matches_model("gemini", "gemini-3-flash")));
    }

    /// An account-wide bucket is used as-is rather than synthesised over.
    #[test]
    fn a_gemini_account_wide_bucket_is_not_duplicated() {
        let body = json!({ "buckets": [
            { "remainingFraction": 0.4, "resetTime": "2026-08-18T00:00:00Z" },
            { "modelId": "gemini-3-pro", "remainingFraction": 0.9 },
        ]});
        let w = normalize_gemini_buckets(&body);
        assert_eq!(w.iter().filter(|x| x["key"] == "1d").count(), 1);
        assert_eq!(gate_of(&w, NOW).unwrap().account_window().unwrap().used_percent, 60.0);
    }

    /// A body with no readable fraction must not read as a free window.
    #[test]
    fn gemini_without_fractions_yields_no_windows() {
        assert!(normalize_gemini_buckets(&json!({ "buckets": [{ "modelId": "x" }] })).is_empty());
        assert!(normalize_gemini_buckets(&json!({ "error": { "code": 403 } })).is_empty());
    }

    /// Kimi's newer shape: one row per scope, `all` being the subscription-wide
    /// one. Its numbers are request counts, which the gate reads as a fraction
    /// like any other.
    #[test]
    fn kimi_data_rows_split_account_wide_from_per_model() {
        let body = json!({ "data": [
            { "model_name": "all", "used": 620, "limit": 1000, "resetTime": "2026-08-24T00:00:00Z",
              "duration": 7, "timeUnit": "DAY" },
            { "model_name": "kimi-k2.7", "used": 300, "limit": 300, "duration": 5, "timeUnit": "HOUR",
              "reset_in": 3600 },
        ]});
        let w = normalize_kimi_usage(&body);
        assert_eq!(w[0]["key"], "7d");
        assert_eq!(w[0]["used_percent"], 62.0);
        assert_eq!(w[1]["key"], "ws_kimi-k2.7");
        assert_eq!(w[1]["window_seconds"], 18_000);

        let gate = gate_of(&w, NOW).unwrap();
        assert_eq!(gate.account_window().unwrap().key, "7d");
        assert!(gate.model_windows.iter().any(|w| w.exhausted() && w.matches_model("kimi", "kimi-k2.7-turbo")), "a spent model window blocks that model");
    }

    /// Kimi's other shape: a `limits` array of `{window, detail}` pairs, with
    /// the used count left to be derived from what remains.
    #[test]
    fn kimi_limit_rows_derive_usage_from_the_remainder() {
        let body = json!({ "limits": [
            { "window": { "duration": 300, "timeUnit": "MINUTES" },
              "detail": { "limit": 400, "remaining": 100, "reset_in": 1800 } },
        ]});
        let w = normalize_kimi_usage(&body);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0]["key"], "5h");
        assert_eq!(w[0]["used_percent"], 75.0);
        assert_eq!(w[0]["window_seconds"], 18_000);
    }

    /// A row with nothing to divide by is dropped: 0/0 would report a free
    /// window on an account nobody can read.
    #[test]
    fn kimi_rows_without_a_limit_are_dropped() {
        assert!(normalize_kimi_usage(&json!({ "data": [{ "model_name": "all", "used": 5 }] })).is_empty());
        assert!(normalize_kimi_usage(&json!({ "data": [{ "limit": 0, "used": 0 }] })).is_empty());
        assert!(normalize_kimi_usage(&json!({ "message": "unauthorized" })).is_empty());
    }

    /// xAI's block, if it sends one. The weekly allowance is a window worth
    /// gating on; the per-minute burst limit beside it is not, and reading it
    /// as one would pull a *busy* account off the market.
    #[test]
    fn a_burst_limit_is_not_mistaken_for_a_spent_subscription() {
        let w = normalize_ratelimit_headers(
            &headers(&[
                ("x-ratelimit-limit-requests", "1000"),
                ("x-ratelimit-remaining-requests", "250"),
                ("x-ratelimit-reset-requests", "3d12h"),
                ("x-ratelimit-limit-tokens", "60"),
                ("x-ratelimit-remaining-tokens", "1"),
                ("x-ratelimit-reset-tokens", "6s"),
            ]),
            NOW,
        );
        assert_eq!(w.len(), 1, "the 6-second token window is a burst limit");
        assert_eq!(w[0]["used_percent"], 75.0);
        assert_eq!(w[0]["reset_at"], NOW + 3 * 86_400 + 12 * 3_600);
        // Three and a half days left is a weekly pool part-spent, not a
        // three-and-a-half-day window.
        assert_eq!(w[0]["key"], "7d");
        assert_eq!(w[0]["label"], "7d requests");
        assert_eq!(gate_of(&w, NOW).unwrap().account_window().unwrap().used_percent, 75.0);
    }

    /// The horizon a header reports shrinks all week; the window it belongs to
    /// does not. Rounding up onto the ladder is what keeps one window from
    /// being relabelled every hour.
    #[test]
    fn a_reset_horizon_is_rounded_up_to_a_window_vendors_actually_use() {
        assert_eq!(window_from_horizon(1_800), 3_600);
        assert_eq!(window_from_horizon(3_600), 3_600);
        assert_eq!(window_from_horizon(4_000), 18_000);
        assert_eq!(window_from_horizon(80_000), 86_400);
        assert_eq!(window_from_horizon(302_400), 604_800);
        // Nothing sends a wider one; a month is the last rung rather than a
        // number that grows without bound.
        assert_eq!(window_from_horizon(999 * 86_400), 30 * 86_400);
    }

    /// The three spellings of a reset field that are in circulation, none of
    /// which is distinguishable from the others by anything but its shape.
    #[test]
    fn a_reset_field_is_read_as_absolute_or_relative_by_magnitude() {
        // Unix instant.
        assert_eq!(parse_reset_field("1786951999", NOW), Some(1_786_951_999));
        // Seconds from now.
        assert_eq!(parse_reset_field("1800", NOW), Some(NOW + 1800));
        // Go-style durations.
        assert_eq!(parse_reset_field("6m0s", NOW), Some(NOW + 360));
        assert_eq!(parse_reset_field("1h30m", NOW), Some(NOW + 5400));
        assert_eq!(parse_reset_field("250ms", NOW), Some(NOW));
        assert_eq!(parse_reset_field("", NOW), None);
        assert_eq!(parse_reset_field("soon", NOW), None);
    }

    /// A response with no rate-limit block must not read as "0% used".
    #[test]
    fn ratelimit_headerless_response_yields_no_windows() {
        assert!(normalize_ratelimit_headers(&headers(&[("content-type", "application/json")]), NOW).is_empty());
        // Half a block is not a window either.
        assert!(normalize_ratelimit_headers(&headers(&[("x-ratelimit-limit-requests", "100")]), NOW).is_empty());
    }

    /// Which providers can be asked while idle, and which can only be listened
    /// to. Getting this wrong either wastes a request on an endpoint that does
    /// not exist or leaves a readable account on the local estimate.
    #[test]
    fn only_providers_with_a_free_endpoint_are_asked() {
        for p in ["claude", "claude_work", "gemini", "antigravity", "kimi"] {
            assert!(has_usage_endpoint(p), "{p} answers a free usage endpoint");
        }
        for p in ["codex", "xai", "xai_api", "kimi_api", "deepseek", "custom"] {
            assert!(!has_usage_endpoint(p), "{p} has nothing free to read");
        }
    }

    #[test]
    fn antigravity_quota_keeps_model_readings_without_inventing_a_window() {
        let windows = normalize_antigravity_buckets(&json!({"buckets": [
            {"modelId": "models/claude-opus-5-5", "remainingFraction": 0.75},
            {"modelId": "claude-opus-5-5", "remainingFraction": 0.5, "resetTime": "2026-12-04T18:00:00Z"},
            {"modelId": "gemini-4-neon", "remainingFraction": 0.0},
            {"modelId": "unknown", "remainingFraction": 1.1},
            {"modelId": "missing"},
        ]}));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0]["key"], "ws_claude-opus-5-5");
        assert_eq!(windows[0]["used_percent"], 50.0);
        assert_eq!(windows[0]["reset_at"], 1_796_407_200_i64);
        assert_eq!(windows[0]["window_seconds"], 0);
        assert_eq!(windows[1]["used_percent"], 100.0);
        assert!(windows[1]["reset_at"].is_null());
    }
}

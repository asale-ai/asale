//! Subscription discovery (spec §3). The `ToolAdapter` trait abstracts each
//! provider's OAuth refresh + quota. Concrete adapters (claude/gemini/…)
//! implement it; the Tauri layer drives the OAuth browser flow and keychain.
//!
//! Quota probing (§P0-1): the upstreams expose no public "remaining tokens" API
//! for OAuth subscriptions, so we estimate the rolling window from the account's
//! plan cap minus the tokens this device has served in the last window (tracked
//! locally in `provider_records`). This is a real local-measurement estimate,
//! not a hard-coded constant — the caller supplies `used_in_window`.

use async_trait::async_trait;
use std::time::Duration;

/// Providers the client can publish (claude_work shares the claude upstream).
///
/// Defined in `asale-protocol` because the provider name travels on the wire in
/// every `supply.declare`; the server matches on the same enum.
pub use asale_protocol::ids::{Provider, Wire};

/// A held subscription token (access token kept in keychain; here we carry the
/// reference + expiry metadata).
#[derive(Debug, Clone)]
pub struct AccountToken {
    pub provider: Provider,
    pub account_id: String,
    pub keychain_ref: String,
    pub expires_at: Option<i64>,
    pub plan: Option<String>,
}

/// The result of a successful token refresh (spec §3.4).
#[derive(Debug, Clone)]
pub struct RefreshedToken {
    pub access_token: String,
    /// Some providers (Google) do not rotate the refresh token; then this is None.
    pub refresh_token: Option<String>,
    /// Absolute unix seconds when the new access token expires, if known.
    pub expires_at: Option<i64>,
}

/// The upstream endpoint info a publisher injects into (base URL + default UA).
#[derive(Debug, Clone)]
pub struct UpstreamSpec {
    pub base_url: String,
    pub default_headers: Vec<(String, String)>,
}

// ── Plan → rolling-window cap (a scale for the seller's own cap, nothing more) ──
//
// Upstreams don't publish exact token caps for OAuth plans; these are
// conservative published-tier guesses.
//
// **This number no longer gates anything.** It used to be the ceiling in
// `cap − locally-served = quota_remaining`, and a subscription whose lanes had
// served more than the guess left the market until the estimate recovered —
// while the upstream was still accepting its traffic. In production that took
// the only seller of a model off the market for minutes at a time, several
// times a day: 4.4M is what a Max 20× was guessed to be worth per window, and
// four minutes of real agent traffic went straight through it without moving
// Anthropic's own utilisation reading at all.
//
// What stops a subscription now is the subscription: a 429 (or a spent window
// the vendor names in its own reading), handled account-wide in
// `pool::AccountPool::on_error`. This is left only as the denominator behind
// "sell at most X% of my plan a day" on the Sell page — a number the operator
// picks, not one that withholds supply on its own.

/// Testing override for the cap below, in tokens. Unset (or 0) keeps the plan
/// guess. Only affects how the daily-cap slider is scaled.
const WINDOW_CAP_OVERRIDE_ENV: &str = "ASALE_PLAN_WINDOW_CAP";

/// Rough per-window capacity of a provider+plan, for sizing the operator's own
/// daily sell cap. Never a gate — see the note above.
pub fn plan_window_cap(provider: Provider, plan: Option<&str>) -> u64 {
    if let Some(cap) = std::env::var(WINDOW_CAP_OVERRIDE_ENV).ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|c| *c > 0) {
        return cap;
    }
    let p = plan.unwrap_or("").to_ascii_lowercase();
    match provider {
        Provider::Claude | Provider::ClaudeWork => {
            if p.contains("max20") || p.contains("max_20") || p.contains("max 20") {
                4_400_000
            } else if p.contains("max") {
                2_200_000
            } else if p.contains("team") || p.contains("enterprise") || p.contains("work") {
                1_500_000
            } else if p.contains("pro") {
                1_100_000
            } else {
                // Free / unknown: lowest paid-tier estimate, stay conservative.
                220_000
            }
        }
        Provider::Codex => {
            if p.contains("pro") {
                2_000_000
            } else if p.contains("plus") {
                1_000_000
            } else {
                200_000
            }
        }
        Provider::Gemini | Provider::Antigravity => {
            if p.contains("ultra") {
                3_000_000
            } else if p.contains("pro") || p.contains("advanced") {
                1_500_000
            } else {
                300_000
            }
        }
        // Everything else publishes no token allowance to read a plan out of —
        // Kimi Code and the Grok CLI express their limits as requests over a
        // window, and a metered key bills against a balance rather than being
        // capped at all — so the window is a flat number the table carries
        // (`WindowCap::Fixed`), and the per-account daily cap on the Sell page
        // is the control that actually matters for them.
        //
        // Their *utilisation* is a separate question with a better answer:
        // `commands::usage` reads Kimi's own `coding/v1/usages` and banks
        // whatever xAI volunteers on `x-ratelimit-*`, and the gate works in
        // fractions of a window, so a request-counted percentage decides
        // whether to keep selling just as well as a token-counted one. This
        // number only sizes the offer once that decision is made.
        other => match asale_protocol::spec(other).window_cap {
            asale_protocol::WindowCap::Fixed(cap) => cap,
            // The three plan-based families are the arms above; this is
            // unreachable, and a low-balled answer is the safe way to be wrong.
            asale_protocol::WindowCap::Plan => 200_000,
        },
    }
}

/// The window declared for a metered key, re-exported so callers that size an
/// offer do not each reach into the protocol crate for it.
pub use asale_protocol::providers::CUSTOM_WINDOW_TOKENS;

/// Per-provider adapter contract (spec §3.1).
#[async_trait]
pub trait ToolAdapter: Send + Sync {
    fn provider(&self) -> Provider;

    /// Refresh an access token using the stored refresh token (spec §3.4).
    async fn refresh(&self, refresh_token: &str) -> anyhow::Result<RefreshedToken> {
        self.refresh_with_http(&crate::http::upstream(), refresh_token).await
    }

    async fn refresh_account(
        &self, refresh_token: &str, proxy: &crate::http::ProxyPref,
    ) -> anyhow::Result<RefreshedToken> {
        let http = if self.provider() == Provider::Antigravity {
            crate::http::for_antigravity(proxy)
        } else {
            crate::http::for_subscription(proxy)
        };
        self.refresh_with_http(&http, refresh_token).await
    }

    async fn refresh_with_http(
        &self, http: &reqwest::Client, refresh_token: &str,
    ) -> anyhow::Result<RefreshedToken>;

    /// How long before expiry to proactively refresh (spec §3.1 `refresh_lead`).
    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(300)
    }

    /// The upstream endpoint + UA profile for this provider.
    fn upstream(&self) -> UpstreamSpec;
}

/// A refresh token may have been consumed even if the reply was lost. Only
/// explicit transient HTTP failures qualify for a bounded retry.
#[derive(Debug)]
pub enum ClaudeRefreshError {
    AccountOnHold,
    Rejected,
    Retryable { retry_after: u64 },
    Unknown,
}

impl std::fmt::Display for ClaudeRefreshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AccountOnHold => "Claude account restricted, review the account with Anthropic",
            Self::Rejected => "Claude rejected the refresh token, sign in again",
            Self::Retryable { .. } => "Claude refresh temporarily unavailable",
            Self::Unknown => "Claude refresh outcome unknown, sign in again",
        })
    }
}

impl std::error::Error for ClaudeRefreshError {}

fn claude_refresh_error(status: u16, body: &serde_json::Value, retry_after: u64) -> ClaudeRefreshError {
    let error = &body["error"];
    // A hold needs a structured, provider-specific signal. Never infer it
    // from a generic authentication failure or free-form security notice.
    if status == 400 && error.as_str().is_some_and(|s| s.trim().eq_ignore_ascii_case("invalid_grant")) {
        let hold = body["error_description"].as_str().is_some_and(|s| s.trim().eq_ignore_ascii_case("account_on_hold"));
        let restricted = body["error_uri"].as_str().and_then(|s| reqwest::Url::parse(s.trim()).ok()).is_some_and(|url| {
            url.scheme() == "https" && url.host_str() == Some("claude.ai") && url.port().is_none()
                && url.username().is_empty() && url.password().is_none()
                && url.path_segments().and_then(|mut parts| parts.next()).is_some_and(|s| s.eq_ignore_ascii_case("restricted"))
        });
        if hold || restricted {
            return ClaudeRefreshError::AccountOnHold;
        }
    }
    let rejected = [error.as_str(), error["type"].as_str(), error["code"].as_str(), body["code"].as_str()]
        .into_iter().flatten().any(|code| matches!(code, "invalid_grant" | "invalid_client" | "token_revoked"
            | "refresh_token_expired" | "refresh_token_reused" | "refresh_token_invalidated" | "account_on_hold"));
    if rejected || status == 401 {
        ClaudeRefreshError::Rejected
    } else if status == 429 || (500..600).contains(&status) {
        ClaudeRefreshError::Retryable { retry_after }
    } else {
        ClaudeRefreshError::Unknown
    }
}

/// Turn a token-endpoint response into a `RefreshedToken`, reporting the HTTP
/// status when the endpoint refused us.
///
/// The status matters more than the body here: a 403 from a provider's token
/// endpoint is not an OAuth error at all, it is the edge refusing the
/// connection (region blocks answer even unauthenticated endpoints this way),
/// and the fix is a proxy — not a re-login. Without the status the caller only
/// saw "missing access_token" and could not tell the two apart.
pub async fn parse_token_response(provider: &str, resp: reqwest::Response) -> anyhow::Result<RefreshedToken> {
    let status = resp.status();
    let retry_after = resp.headers().get(reqwest::header::RETRY_AFTER)
        .and_then(|h| h.to_str().ok()?.parse().ok()).unwrap_or(0);
    let body = resp.text().await.unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
    if provider == "claude" {
        if !status.is_success() {
            return Err(claude_refresh_error(status.as_u16(), &v, retry_after).into());
        }
        // Never include a token response in logs, even when it is malformed.
        let mut token = parse_refresh_response(&v).map_err(|_| ClaudeRefreshError::Unknown)?;
        if token.access_token.trim().is_empty() || !token.expires_at.is_some_and(|at| at > now_secs() + 300) {
            return Err(ClaudeRefreshError::Unknown.into());
        }
        token.refresh_token = token.refresh_token.filter(|s| !s.trim().is_empty());
        return Ok(token);
    }
    if status.is_success() {
        return parse_refresh_response(&v);
    }
    if status == reqwest::StatusCode::FORBIDDEN {
        anyhow::bail!(
            "{provider} token endpoint refused the request (HTTP 403: {body}). \
             This is the provider blocking the connection itself, not an expired login — \
             set {} to a reachable proxy (e.g. http://127.0.0.1:7890) and restart the daemon.",
            crate::http::PROXY_ENV
        );
    }
    anyhow::bail!("{provider} token refresh failed (HTTP {status}): {body}")
}

/// Parse a token endpoint JSON response into a `RefreshedToken`.
pub fn parse_refresh_response(v: &serde_json::Value) -> anyhow::Result<RefreshedToken> {
    let access = v
        .get("access_token")
        .and_then(|x| x.as_str())
        .ok_or_else(|| anyhow::anyhow!("refresh response missing access_token"))?
        .to_string();
    let refresh = v.get("refresh_token").and_then(|x| x.as_str()).map(String::from);
    let expires_at = v.get("expires_in").and_then(|x| x.as_i64()).and_then(|secs| now_secs().checked_add(secs));
    Ok(RefreshedToken { access_token: access, refresh_token: refresh, expires_at })
}

/// Whether a token with `expires_at` should be refreshed now given the lead.
pub fn needs_refresh(expires_at: Option<i64>, lead: Duration, now: i64) -> bool {
    match expires_at {
        Some(exp) => now + lead.as_secs() as i64 >= exp,
        None => false, // unknown expiry: refresh reactively on 401, not here.
    }
}

fn now_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

// ── Which plan a Claude subscription is on ──────────────────────────────────
//
// Anthropic's OAuth token exchange does not say. The response carries
// `account` (email + uuid) and `organization`, and neither has ever held a
// `subscription_type` — which is what `account_plan` looks for, and why every
// Claude login lands on the unknown-plan branch of `plan_window_cap` and sells
// like the lowest paid tier. A Max 20× subscription was being metered at 220k
// tokens per five hours instead of 4.4M: a factor of twenty.
//
// `oauth/profile` does say, three ways, and this reads all three because they
// disagree in precision:
//
// ```json
// { "account":      { "has_claude_max": true, "has_claude_pro": false },
//   "organization": { "organization_type": "claude_max",
//                     "rate_limit_tier":   "default_claude_max_20x" } }
// ```
//
// `rate_limit_tier` is the only one that separates Max 5× from Max 20×, and it
// is named after the thing we are trying to size — the rate limit itself.

/// A Claude plan label from an `oauth/profile` body (or any other object
/// carrying the same `account`/`organization` pair — the token exchange's
/// response has the same shape, it just usually says less).
///
/// The strings returned are the vocabulary [`plan_window_cap`] matches on, not
/// Anthropic's: `max20`, `max5`, `max`, `team`, `pro`. An unrecognised tier
/// falls through to the coarser fields rather than being passed along verbatim,
/// so a tier name we have never seen cannot silently match `contains("pro")`
/// and mis-size a Max account.
///
/// Precision is deliberately lost downward, never upward: `organization_type`
/// says `claude_max` without saying which multiple, and that resolves to `max`
/// (2.2M, the 5× estimate) rather than to the 20× one. Over-declaring supply
/// sends the market work the upstream then refuses, which costs this device its
/// reputation; under-declaring only costs an offer.
pub fn claude_plan_from_profile(body: &serde_json::Value) -> Option<String> {
    let org = &body["organization"];
    let tier = org["rate_limit_tier"].as_str().unwrap_or("").to_ascii_lowercase();
    // `default_claude_max_20x`, `default_claude_max_5x`, `default_claude_pro`…
    let from_tier = if tier.contains("max") && (tier.contains("20x") || tier.contains("_20")) {
        Some("max20")
    } else if tier.contains("max") {
        Some("max5")
    } else if tier.contains("team") || tier.contains("enterprise") {
        Some("team")
    } else if tier.contains("pro") {
        Some("pro")
    } else {
        None
    };
    if let Some(p) = from_tier {
        return Some(p.to_string());
    }
    // `claude_max` / `claude_pro` / `claude_team`: the plan without the multiple.
    let kind = org["organization_type"].as_str().unwrap_or("").to_ascii_lowercase();
    let from_kind = if kind.contains("max") {
        Some("max")
    } else if kind.contains("team") || kind.contains("enterprise") {
        Some("team")
    } else if kind.contains("pro") {
        Some("pro")
    } else {
        None
    };
    if let Some(p) = from_kind {
        return Some(p.to_string());
    }
    // The booleans on the account itself — the last thing left, and still worth
    // twice the unknown-plan default.
    let acct = &body["account"];
    if acct["has_claude_max"].as_bool() == Some(true) {
        return Some("max".into());
    }
    if acct["has_claude_pro"].as_bool() == Some(true) {
        return Some("pro".into());
    }
    None
}

/// Read `api.anthropic.com/api/oauth/profile` with a subscription's own bearer.
///
/// Free — it spends no subscription quota — and the only place the plan is
/// stated at all. Region blocks answer it the same way they answer everything
/// else (403 "Request not allowed"), so the caller treats a failure as "no
/// answer yet" and keeps whatever plan it already had.
pub async fn fetch_claude_profile(
    http: &reqwest::Client, access_token: &str,
) -> anyhow::Result<serde_json::Value> {
    let resp = http
        .get("https://api.anthropic.com/api/oauth/profile")
        .header("Authorization", format!("Bearer {access_token}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(12))
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("oauth/profile refused the request (HTTP {status}): {}", body.chars().take(200).collect::<String>());
    }
    Ok(resp.json().await?)
}

// ── Claude / Claude Work adapter ────────────────────────────────────────────

/// Claude adapter, shared by every family that signs in with the same Anthropic
/// OAuth client: Claude Code, Claude Work, and an extra-usage account. They
/// differ in the UA profile and in what a buyer may be served from, not in how
/// the token is obtained or refreshed — confirmed against CLIProxyAPI
/// `internal/auth/claude/anthropic_auth.go`.
///
/// Carries the provider rather than a `work` flag: the flag had exactly two
/// states and there are three families, so adding one to a bool would have meant
/// picking which of the other two it got to impersonate.
pub struct ClaudeAdapter {
    pub provider: Provider,
    pub client_id: String,
}

impl ClaudeAdapter {
    /// `provider` must be a Claude family (`Provider::is_claude_family`);
    /// anything else is a caller bug and is treated as plain `claude`.
    pub fn new(provider: Provider, client_id: impl Into<String>) -> ClaudeAdapter {
        let provider = if provider.is_claude_family() { provider } else { Provider::Claude };
        ClaudeAdapter { provider, client_id: client_id.into() }
    }
}

#[async_trait]
impl ToolAdapter for ClaudeAdapter {
    fn provider(&self) -> Provider {
        self.provider
    }

    async fn refresh_with_http(&self, http: &reqwest::Client, refresh_token: &str) -> anyhow::Result<RefreshedToken> {
        // Anthropic OAuth token endpoint accepts a JSON body (§3.2).
        let resp = http
            .post("https://api.anthropic.com/v1/oauth/token")
            .json(&serde_json::json!({
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
                "client_id": self.client_id,
            }))
            .send()
            .await?;
        parse_token_response("claude", resp).await
    }

    fn upstream(&self) -> UpstreamSpec {
        // Distinct UA profiles so the same account family's two supply kinds are
        // distinguishable upstream (§3.2).
        let ua = if self.provider == Provider::ClaudeWork {
            "claude-work/1.0 (desktop)"
        } else {
            asale_protocol::providers::CLAUDE_CLI_USER_AGENT
        };
        UpstreamSpec {
            base_url: "https://api.anthropic.com/v1/messages".into(),
            default_headers: vec![
                ("anthropic-version".into(), "2023-06-01".into()),
                ("user-agent".into(), ua.into()),
            ],
        }
    }
}

// ── Codex adapter ───────────────────────────────────────────────────────────

/// Codex (ChatGPT OAuth) adapter. The client_id is the public identifier from
/// the official Codex CLI (see cc-switch codex_oauth_auth.rs / CLIProxyAPI
/// openai_auth.go). Refresh is a form-encoded call to auth.openai.com.
pub struct CodexAdapter {
    pub client_id: String,
}

impl CodexAdapter {
    pub fn new(client_id: impl Into<String>) -> CodexAdapter {
        CodexAdapter { client_id: client_id.into() }
    }
}

#[async_trait]
impl ToolAdapter for CodexAdapter {
    fn provider(&self) -> Provider {
        Provider::Codex
    }

    async fn refresh_with_http(&self, http: &reqwest::Client, refresh_token: &str) -> anyhow::Result<RefreshedToken> {
        let params = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", self.client_id.as_str()),
            ("scope", "openid profile email"),
        ];
        let resp = http.post("https://auth.openai.com/oauth/token").form(&params).send().await?;
        let mut t = parse_token_response("codex", resp).await?;
        // OpenAI may omit the refresh token on refresh: keep the existing one.
        if t.refresh_token.is_none() {
            t.refresh_token = Some(refresh_token.to_string());
        }
        Ok(t)
    }

    fn upstream(&self) -> UpstreamSpec {
        UpstreamSpec {
            base_url: "https://chatgpt.com/backend-api/codex".into(),
            default_headers: vec![("user-agent".into(), "codex-cli".into())],
        }
    }
}

/// The Codex CLI version claimed when npm cannot be reached.
///
/// `/backend-api/codex/models` answers per calling version: every entry carries
/// a `minimal_client_version`, and a request naming an older one is answered
/// with an empty list rather than an error (`client_version=0.50.0` returns
/// `{"models":[]}` while `0.146.0` returns six models). Each new slug arrives
/// gated behind the release that introduced it, which is how `gpt-6-astra`
/// (`minimal_client_version` 0.153.0) stayed invisible to every seller while
/// this number was 0.146.0 and the accounts could serve it fine.
///
/// So this is the floor, not the claim: what actually goes on the wire is
/// [`crate::executor::codex_cli_version`], asked of npm. Kept in step with the
/// user-agent the gateway builds from `spec(Provider::Codex)` — a test below
/// holds the two together — because that constant is what an un-upgraded seller
/// still sends, and what this one falls back to.
pub const CODEX_CLIENT_VERSION: &str = "0.175.0";

/// The model slugs a ChatGPT account's Codex surface will actually serve.
///
/// A Codex subscription is not entitled to OpenAI's platform model list. The
/// backend serves a per-account, per-plan set that moves with each release and
/// refuses every other slug — including plain `gpt-5.1`, `gpt-5-codex` and
/// `gpt-5.1-codex` — with the same answer regardless of the rest of the body:
///
/// ```text
/// 400 {"detail":"The 'gpt-5.1' model is not supported when using Codex with a ChatGPT account."}
/// ```
///
/// So a lane advertising a model from the catalog alone fails at the upstream
/// call, *after* the request was matched, preauthorized and routed — the
/// publisher wears a failure that was never its fault. The entitled set is only
/// knowable by asking, which is what this does.
///
/// Every returned slug counts, `visibility` included: that field decides what
/// the ChatGPT app's own picker offers, not what the account may ask for.
/// An empty list is a real answer — "this account may not use this surface" —
/// and not an error.
pub async fn codex_servable_models(http: &reqwest::Client, token: &str, chatgpt_account_id: &str) -> anyhow::Result<Vec<String>> {
    let version = crate::executor::codex_cli_version_fresh().await;
    codex_servable_models_for_version(http, token, chatgpt_account_id, &version).await
}

/// Let the publisher key its entitlement cache by the exact version sent.
pub async fn codex_servable_models_for_version(
    http: &reqwest::Client,
    token: &str,
    chatgpt_account_id: &str,
    version: &str,
) -> anyhow::Result<Vec<String>> {
    // The catalog carries every model's full prompt and tool schema — about
    // 850 KB as identity, which through a slow proxy took ~90 s and was cut
    // off by the timeout mid-body ("200 OK: invalid JSON"), leaving the
    // account with no sellable models. Gzip brings it to ~180 KB. reqwest is
    // built without its decompression features, so this one call asks for
    // gzip explicitly and inflates it itself.
    let mut req = http
        .get(format!("https://chatgpt.com/backend-api/codex/models?client_version={version}"))
        .header("authorization", format!("Bearer {token}"))
        .header("originator", "codex_cli_rs")
        .header("user-agent", format!("codex_cli_rs/{version}"))
        .header("accept-encoding", "gzip")
        .timeout(Duration::from_secs(60));
    // Known for an account asale logged in itself; absent on older rows, where
    // the bearer's own claim is the fallback (same as the executor's).
    if !chatgpt_account_id.is_empty() {
        req = req.header("chatgpt-account-id", chatgpt_account_id);
    }
    let resp = req.send().await?;
    let status = resp.status();
    let gzipped = resp
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("gzip"));
    let raw = resp.bytes().await;
    let body: Option<serde_json::Value> = raw.ok().and_then(|b| decode_json_body(&b, gzipped));
    if !status.is_success() {
        let body = body.unwrap_or(serde_json::Value::Null);
        if codex_token_expired(status.as_u16(), &body) {
            return Err(CodexTokenExpired.into());
        }
        anyhow::bail!("codex models {status} (client {version})");
    }
    let body = body.ok_or_else(|| anyhow::anyhow!("codex models {status} (client {version}): invalid JSON"))?;
    parse_codex_models(&body)
        .map_err(|e| anyhow::anyhow!("codex models {status} (client {version}): {e}"))
}

/// Parse a response body, inflating it first when the server gzipped it.
fn decode_json_body(bytes: &[u8], gzipped: bool) -> Option<serde_json::Value> {
    if gzipped {
        use std::io::Read;
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(bytes).read_to_end(&mut out).ok()?;
        serde_json::from_slice(&out).ok()
    } else {
        serde_json::from_slice(bytes).ok()
    }
}

fn parse_codex_models(body: &serde_json::Value) -> anyhow::Result<Vec<String>> {
    let models = body.get("models").and_then(|m| m.as_array())
        .ok_or_else(|| anyhow::anyhow!("missing or invalid models array"))?;
    models.iter().map(|m| {
        m.get("slug").and_then(|s| s.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
            .ok_or_else(|| anyhow::anyhow!("model entry has no valid slug"))
    }).collect()
}

#[derive(Debug, thiserror::Error)]
#[error("token_expired")]
pub struct CodexTokenExpired;

pub fn codex_token_expired(status: u16, body: &serde_json::Value) -> bool {
    status == 401 && body.pointer("/error/code").and_then(serde_json::Value::as_str) == Some("token_expired")
}

// ── Custom endpoint ─────────────────────────────────────────────────────────

/// The models a custom endpoint says it serves.
///
/// `GET {base}/models` is the one call all four dialects answer — Anthropic and
/// Google publish it under the same path OpenAI does — so this doubles as the
/// credential check when an account is connected: a base URL that is not an
/// endpoint of the declared dialect, or a key it refuses, fails here rather
/// than on the first consumer request.
///
/// Ids are returned exactly as the endpoint spells them. Deciding which of them
/// the market can actually trade is the caller's job: that answer belongs to the
/// platform's catalog, not to the endpoint.
pub async fn custom_endpoint_models(base_url: &str, api_key: &str, wire: Wire) -> anyhow::Result<Vec<String>> {
    models_at(base_url, "", api_key, wire).await
}

/// Every model an aggregator serves, across every modality.
///
/// One extra call per non-text modality, because `GET /models` answers with the
/// **text** catalogue and nothing else: OpenRouter's image, video, speech and
/// transcription models are separate result sets behind `?output_modalities=`,
/// and an aggregator account probed the ordinary way lists 421 chat models and
/// not one of the things this platform sells it for.
///
/// The text call is the one that decides success. A media set that fails to
/// load costs those lanes until the next refresh, which is the right trade
/// against failing the whole account over one of five requests — and against
/// the opposite failure, where a transient error on the *text* call would land
/// an aggregator account advertising only its video models.
pub async fn aggregator_endpoint_models(base_url: &str, api_key: &str, wire: Wire) -> anyhow::Result<Vec<String>> {
    let mut models = models_at(base_url, "", api_key, wire).await?;
    for modality in asale_protocol::Modality::ALL.iter().filter(|m| m.upstream_path().is_some()) {
        match models_at(base_url, &format!("?output_modalities={modality}"), api_key, wire).await {
            Ok(more) => models.extend(more),
            Err(e) => tracing::warn!(%modality, "could not list the aggregator's {modality} models: {e}"),
        }
    }
    models.sort();
    models.dedup();
    Ok(models)
}

async fn models_at(
    base_url: &str,
    query: &str,
    api_key: &str,
    wire: Wire,
) -> anyhow::Result<Vec<String>> {
    let base = base_url.trim().trim_end_matches('/');
    anyhow::ensure!(
        base.starts_with("http://") || base.starts_with("https://"),
        "base URL must start with http:// or https://"
    );
    let url = format!("{base}/models{query}");
    let req = crate::http::upstream().get(&url).timeout(Duration::from_secs(30));
    // The same key, in the header each dialect's hosts read it from — the probe
    // has to fail for the *right* reason, and a bearer sent to an Anthropic
    // endpoint 401s exactly like a bad key.
    let req = match wire {
        Wire::Openai | Wire::Responses => req.header("authorization", format!("Bearer {api_key}")),
        Wire::Claude => req.header("x-api-key", api_key).header("anthropic-version", "2023-06-01"),
        Wire::Gemini => req.header("x-goog-api-key", api_key),
    };
    let resp = req.send().await?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
    if !status.is_success() {
        anyhow::bail!("{url} returned {status}: {body}");
    }
    // Three shapes for one answer: `{"data":[{"id":…}]}` is OpenAI's and
    // Anthropic's, `{"models":[{"name":"models/…"}]}` is Google's, and a bare
    // array is what a few proxies reply with.
    let items = body
        .get("data")
        .and_then(|d| d.as_array())
        .or_else(|| body.get("models").and_then(|m| m.as_array()))
        .or_else(|| body.as_array())
        .ok_or_else(|| anyhow::anyhow!("{url} did not return a model list"))?;
    let mut models: Vec<String> = items
        .iter()
        .filter_map(|m| {
            m.get("id")
                .and_then(|i| i.as_str())
                // Google names them `models/gemini-3.5-flash`; the id the rest
                // of the world uses is the tail, and it is what the catalog and
                // the request path both want.
                .or_else(|| m.get("name").and_then(|n| n.as_str()).map(|n| n.trim_start_matches("models/")))
                .or_else(|| m.as_str())
        })
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    models.sort();
    models.dedup();
    Ok(models)
}

/// Whether a custom endpoint serves the Responses route as well as the chat
/// one.
///
/// Asked with one POST of an empty body: the route itself answers `400` (no
/// model, no input), a host that does not have it answers `404`/`405`. Nothing
/// is generated and nothing is billed either way — the request never gets as
/// far as a model.
///
/// It is only worth asking of an endpoint already known to speak the OpenAI
/// schema, and the answer only matters for [`crate::pool::needs_responses_wire`]
/// models. Only a status that means "I read your request and it was malformed"
/// counts as a yes, because the cost of the two mistakes is not symmetric: a
/// false no drops those few models from one endpoint's offer, while a false yes
/// routes every one of their requests into a 404 the buyer pays a turn for. So
/// anything else — unreachable, `404`, an auth wall, a proxy that answers `500`
/// to a body it could not parse — reads as no.
///
/// `200` reads as no for the same reason. A real `/responses` cannot succeed on
/// an empty body; something that answers one is a catch-all — a landing page, a
/// proxy that swallows every path — and believing it is exactly the false yes
/// this asymmetry is written to avoid.
pub async fn custom_endpoint_has_responses(base_url: &str, api_key: &str) -> bool {
    let base = base_url.trim().trim_end_matches('/');
    let url = match base.ends_with("/responses") {
        true => base.to_string(),
        false => format!("{base}/responses"),
    };
    let sent = crate::http::upstream()
        .post(&url)
        .timeout(Duration::from_secs(15))
        .header("authorization", format!("Bearer {api_key}"))
        .json(&serde_json::json!({}))
        .send()
        .await;
    match sent {
        Ok(r) => matches!(r.status().as_u16(), 400 | 422),
        Err(_) => false,
    }
}

/// The dialect an endpoint answers on, found by asking.
///
/// Connecting one is the moment its operator is least sure what it speaks — a
/// reseller's docs say "OpenAI-compatible" for a host that also serves
/// `/messages`, and the answer decides every request afterwards. So the probe
/// tries each dialect in turn and reports the first that answers, rather than
/// making the operator guess and discover the mistake on the first sale.
///
/// Order is by how much supply each dialect actually carries. The error
/// returned is the first one's: it is the likeliest endpoint, so its refusal is
/// the most useful thing to show.
pub async fn detect_custom_endpoint_wire(
    base_url: &str,
    api_key: &str,
) -> anyhow::Result<(Wire, Vec<String>)> {
    let mut first_err = None;
    for wire in [Wire::Openai, Wire::Claude, Wire::Gemini, Wire::Responses] {
        match custom_endpoint_models(base_url, api_key, wire).await {
            Ok(models) if !models.is_empty() => return Ok((wire, models)),
            // An endpoint that answers with an empty list is reachable and
            // authenticated but has nothing to sell. That is a real answer, not
            // a reason to try the next dialect — keep it only if nothing better
            // turns up.
            Ok(_) => {
                first_err.get_or_insert_with(|| {
                    anyhow::anyhow!("the endpoint reports no models, so there is nothing to sell")
                });
            }
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    Err(first_err.unwrap_or_else(|| anyhow::anyhow!("no dialect this client speaks answered")))
}

// ── Gemini adapter ──────────────────────────────────────────────────────────

/// Gemini (gemini-cli installed-app) adapter. client_id/secret are the public
/// values published in gemini-cli source (see cc-switch `subscription.rs`).
pub struct GeminiAdapter {
    pub client_id: String,
    pub client_secret: String,
}

impl GeminiAdapter {
    pub fn new(client_id: impl Into<String>, client_secret: impl Into<String>) -> GeminiAdapter {
        GeminiAdapter { client_id: client_id.into(), client_secret: client_secret.into() }
    }
}

impl GeminiAdapter {
    async fn refresh_with_client(&self, http: &reqwest::Client, provider: &str, refresh_token: &str) -> anyhow::Result<RefreshedToken> {
        let params = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.as_str()),
        ];
        let response = http.post("https://oauth2.googleapis.com/token")
            .form(&params).timeout(Duration::from_secs(30)).send().await?;
        let mut token = parse_token_response(provider, response).await?;
        if token.refresh_token.is_none() {
            token.refresh_token = Some(refresh_token.to_string());
        }
        Ok(token)
    }
}

#[async_trait]
impl ToolAdapter for GeminiAdapter {
    fn provider(&self) -> Provider {
        Provider::Gemini
    }

    async fn refresh_with_http(&self, http: &reqwest::Client, refresh_token: &str) -> anyhow::Result<RefreshedToken> {
        self.refresh_with_client(http, "gemini", refresh_token).await
    }

    fn upstream(&self) -> UpstreamSpec {
        UpstreamSpec {
            base_url: crate::gemini::CODE_ASSIST.into(),
            default_headers: vec![("user-agent".into(), crate::gemini::user_agent("gemini-2.5-pro"))],
        }
    }
}

/// Antigravity uses its own OAuth client while sharing Google's refresh protocol.
pub struct AntigravityAdapter(pub GeminiAdapter);

impl AntigravityAdapter {
    /// Antigravity 专用刷新（UA、状态码、in-band 错误、expires_in 校验与上限、
    /// refresh token 作废识别），见 [`crate::antigravity::refresh_token`]。
    pub async fn refresh_with(&self, http: &reqwest::Client, refresh_token: &str) -> anyhow::Result<RefreshedToken> {
        crate::antigravity::refresh_token(http, &self.0.client_id, &self.0.client_secret, refresh_token).await
    }
}

#[async_trait]
impl ToolAdapter for AntigravityAdapter {
    fn provider(&self) -> Provider { Provider::Antigravity }

    async fn refresh_with_http(&self, http: &reqwest::Client, refresh_token: &str) -> anyhow::Result<RefreshedToken> {
        self.refresh_with(http, refresh_token).await
    }

    fn upstream(&self) -> UpstreamSpec {
        UpstreamSpec {
            base_url: crate::antigravity::INFERENCE.into(),
            default_headers: vec![("user-agent".into(), crate::antigravity::user_agent())],
        }
    }
}

// ── Device-flow adapters (Kimi Code / Grok CLI subscriptions) ───────────────

/// Adapter for a coding subscription authorised by RFC 8628 device code.
///
/// Moonshot and xAI both ship their subscription through a CLI that authorises
/// this way: no redirect URI to register, the user approves a short code in a
/// browser, and the client polls for the token. Refresh is an ordinary
/// form-encoded `refresh_token` grant, which is all this adapter has to do —
/// the interactive half lives in [`crate::device_flow`].
///
/// Endpoints and client ids are the public values the vendor CLIs ship,
/// confirmed against CLIProxyAPI (`internal/auth/kimi`, `internal/auth/xai`).
pub struct DeviceFlowAdapter {
    provider: Provider,
    token_url: String,
    client_id: &'static str,
    base_url: &'static str,
    user_agent: &'static str,
}

impl DeviceFlowAdapter {
    pub fn kimi() -> DeviceFlowAdapter {
        DeviceFlowAdapter {
            provider: Provider::Kimi,
            token_url: crate::device_flow::KIMI_TOKEN_URL.to_string(),
            client_id: crate::device_flow::KIMI_CLIENT_ID,
            base_url: "https://api.kimi.com/coding",
            user_agent: "kimi-cli/1.0",
        }
    }

    /// xAI resolves its token endpoint through OIDC discovery. The discovered
    /// value is passed in so a refresh never has to make two calls; the
    /// published default is used when the caller has not discovered one yet.
    pub fn xai(token_url: Option<String>) -> DeviceFlowAdapter {
        DeviceFlowAdapter {
            provider: Provider::Xai,
            token_url: token_url.unwrap_or_else(|| crate::device_flow::XAI_TOKEN_URL_FALLBACK.to_string()),
            client_id: crate::device_flow::XAI_CLIENT_ID,
            base_url: "https://cli-chat-proxy.grok.com/v1",
            user_agent: "xai-grok-workspace/1.0.50",
        }
    }

    /// The adapter for a device-flow provider, or `None` for any other.
    pub fn for_provider(p: Provider) -> Option<DeviceFlowAdapter> {
        match p {
            Provider::Kimi => Some(DeviceFlowAdapter::kimi()),
            Provider::Xai => Some(DeviceFlowAdapter::xai(None)),
            _ => None,
        }
    }
}

#[async_trait]
impl ToolAdapter for DeviceFlowAdapter {
    fn provider(&self) -> Provider {
        self.provider
    }

    async fn refresh_with_http(&self, http: &reqwest::Client, refresh_token: &str) -> anyhow::Result<RefreshedToken> {
        let params = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", self.client_id),
        ];
        let resp = http
            .post(&self.token_url)
            .header("accept", "application/json")
            .form(&params)
            .send()
            .await?;
        let mut t = parse_token_response(self.provider.as_str(), resp).await?;
        // Neither vendor is documented to rotate the refresh token, and both
        // omit it on refresh in practice — dropping it would log the publisher
        // out at the next renewal.
        if t.refresh_token.is_none() {
            t.refresh_token = Some(refresh_token.to_string());
        }
        Ok(t)
    }

    fn upstream(&self) -> UpstreamSpec {
        UpstreamSpec {
            base_url: self.base_url.into(),
            default_headers: vec![("user-agent".into(), self.user_agent.into())],
        }
    }
}

// ── API-key adapters (Moonshot / xAI / DeepSeek platforms) ─────────────────

/// Adapter for a provider whose credential is a long-lived API key.
///
/// This is the *metered platform* half of each vendor, not the subscription:
/// there is no authorization code to exchange and no refresh token to rotate,
/// because the key the user pastes is the whole credential and stays valid
/// until they revoke it. That makes `refresh` unreachable in normal operation —
/// an API-key account is stored without an expiry, and `needs_refresh(None, ..)`
/// is false — so it fails loudly rather than pretending to have renewed
/// something.
///
/// One type covers all of them because the difference between them is a host
/// and a name — both read off `asale_protocol::providers` — not behaviour.
pub struct ApiKeyAdapter {
    spec: &'static asale_protocol::ProviderSpec,
}

impl ApiKeyAdapter {
    /// Moonshot's platform API. Its `api_base` is the mainland deployment; a
    /// key issued by the global one (`api.moonshot.ai`) is rejected there and
    /// vice versa, which is why connecting one probes both.
    pub fn kimi() -> ApiKeyAdapter {
        ApiKeyAdapter { spec: asale_protocol::spec(Provider::KimiApi) }
    }

    pub fn xai() -> ApiKeyAdapter {
        ApiKeyAdapter { spec: asale_protocol::spec(Provider::XaiApi) }
    }

    /// DeepSeek's platform API — the one vendor here with no coding
    /// subscription beside it, so there is no second host a key could belong to
    /// and no product name to disambiguate.
    pub fn deepseek() -> ApiKeyAdapter {
        ApiKeyAdapter { spec: asale_protocol::spec(Provider::Deepseek) }
    }

    /// The adapter for an API-key provider, or `None` for one that uses OAuth.
    ///
    /// Table-driven: a new key-connected provider needs no arm here, only a row
    /// with `Credential::ApiKey`. `custom` is the exception — its host belongs
    /// to its operator and arrives with the account, so there is no static
    /// upstream for this adapter to describe.
    pub fn for_provider(p: Provider) -> Option<ApiKeyAdapter> {
        if p == Provider::Custom || !asale_protocol::ids::is_api_key_provider(p) {
            return None;
        }
        Some(ApiKeyAdapter { spec: asale_protocol::spec(p) })
    }
}

#[async_trait]
impl ToolAdapter for ApiKeyAdapter {
    fn provider(&self) -> Provider {
        self.spec.provider
    }

    async fn refresh_with_http(&self, _http: &reqwest::Client, _refresh_token: &str) -> anyhow::Result<RefreshedToken> {
        anyhow::bail!(
            "{} accounts authenticate with an API key, which never expires and cannot be refreshed — \
             if upstream is rejecting it the key was revoked or rotated, and the fix is to paste the new one",
            self.spec.provider
        )
    }

    fn upstream(&self) -> UpstreamSpec {
        UpstreamSpec {
            base_url: self.spec.api_base.into(),
            default_headers: vec![("user-agent".into(), self.spec.user_agent.into())],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_catalog_body_inflates_gzip_and_rejects_truncation() {
        use std::io::Write;
        let json = br#"{"models":[{"slug":"gpt-5.5"}]}"#;
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(json).unwrap();
        let gz = enc.finish().unwrap();
        let v = decode_json_body(&gz, true).expect("gzip body inflates");
        assert_eq!(parse_codex_models(&v).unwrap(), vec!["gpt-5.5".to_string()]);
        assert!(decode_json_body(json, false).is_some(), "identity body still parses");
        // A body cut off mid-transfer is an error, never an empty catalog.
        assert!(decode_json_body(&gz[..gz.len() / 2], true).is_none());
        assert!(decode_json_body(&json[..json.len() - 5], false).is_none());
    }

    #[test]
    fn codex_catalog_distinguishes_empty_from_malformed() {
        use serde_json::json;
        assert!(parse_codex_models(&json!({"models": []})).unwrap().is_empty());
        assert_eq!(parse_codex_models(&json!({"models": [{"slug": "gpt-test"}]})).unwrap(), vec!["gpt-test"]);
        for invalid in [json!(null), json!({}), json!({"models": {}}), json!({"models": [{"id": "gpt-test"}]}), json!({"models": [{"slug": "  "}]})] {
            assert!(parse_codex_models(&invalid).is_err());
        }
    }

    #[tokio::test]
    async fn an_api_key_account_is_never_refreshed_and_says_why() {
        for p in [Provider::KimiApi, Provider::XaiApi, Provider::Qwen, Provider::Deepseek] {
            let a = ApiKeyAdapter::for_provider(p).expect("api-key provider has an adapter");
            assert_eq!(a.provider(), p);
            // Stored with no expiry, so the refresh loop skips it outright —
            // this is what keeps `refresh` from ever being called in practice.
            assert!(!needs_refresh(None, a.refresh_lead(), 9_999_999_999));
            let e = a.refresh("whatever").await.unwrap_err().to_string();
            assert!(e.contains("API key"), "the error must name the real cause: {e}");
        }
        for p in [Provider::Claude, Provider::Gemini, Provider::Kimi, Provider::Xai] {
            assert!(ApiKeyAdapter::for_provider(p).is_none(), "{p} is not an API-key provider");
        }
    }

    #[test]
    fn each_flavour_of_a_vendor_points_at_its_own_host() {
        // The subscription and the platform API are different endpoints, and
        // the whole reason they are separate providers is that the credential
        // for one is refused by the other.
        assert_eq!(DeviceFlowAdapter::kimi().upstream().base_url, "https://api.kimi.com/coding");
        assert!(ApiKeyAdapter::kimi().upstream().base_url.contains("moonshot"));
        assert_eq!(DeviceFlowAdapter::xai(None).upstream().base_url, "https://cli-chat-proxy.grok.com/v1");
        assert_eq!(ApiKeyAdapter::xai().upstream().base_url, "https://api.x.ai/v1");
        assert_eq!(
            ApiKeyAdapter::for_provider(Provider::Qwen).unwrap().upstream().base_url,
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );
        // DeepSeek has only the one endpoint, and it is the vendor's own.
        assert_eq!(ApiKeyAdapter::deepseek().upstream().base_url, "https://api.deepseek.com/v1");
    }

    #[test]
    fn the_kimi_device_id_is_stable_and_uuid_shaped() {
        // Re-deriving it must give the same answer: a per-request id would make
        // one publisher look like many machines on one subscription.
        let a = crate::executor::kimi_device_id_for_test("me@example.com");
        assert_eq!(a, crate::executor::kimi_device_id_for_test("me@example.com"));
        assert_ne!(a, crate::executor::kimi_device_id_for_test("other@example.com"));
        let parts: Vec<&str> = a.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12]);
    }

    #[test]
    fn device_flow_adapters_cover_exactly_the_subscription_providers() {
        for p in Provider::ALL {
            let expected = matches!(p, Provider::Kimi | Provider::Xai);
            assert_eq!(DeviceFlowAdapter::for_provider(p).is_some(), expected, "{p}");
        }
        // xAI discovers its token endpoint; the fallback stands in until it has.
        let discovered = DeviceFlowAdapter::xai(Some("https://auth.x.ai/oauth2/token-v2".into()));
        assert_eq!(discovered.provider(), Provider::Xai);
    }

    #[test]
    fn unknown_plan_is_conservative() {
        // Unknown plan must not exceed the lowest tier estimate.
        let unknown = plan_window_cap(Provider::Claude, None);
        let pro = plan_window_cap(Provider::Claude, Some("pro"));
        assert!(unknown < pro);
    }

    #[test]
    fn claude_hold_requires_structured_restriction() {
        let held = |status, body: serde_json::Value| matches!(
            claude_refresh_error(status, &body, 0), ClaudeRefreshError::AccountOnHold
        );
        let hold = serde_json::json!({"error":"invalid_grant", "error_description":"account_on_hold"});
        assert!(held(400, hold.clone()));
        assert!(!held(500, hold));
        assert!(!held(400, serde_json::json!("invalid_grant: not account_on_hold")));
        assert!(!held(400, serde_json::json!({"error":"invalid_grant", "error_description":"Refresh token expired"})));
        assert!(!held(400, serde_json::json!({"error":"invalid_request", "error_description":"account_on_hold"})));
        for (uri, expected) in [
            ("https://claude.ai/restricted?ref=example", true),
            ("https://claude.ai:443/restricted/", true),
            ("https://claude.ai.example.org/restricted", false),
            ("https://claude.ai:8443/restricted", false),
            ("https://claude.ai/restricted-other", false),
            ("http://claude.ai/restricted", false),
        ] {
            assert_eq!(held(400, serde_json::json!({"error":"invalid_grant", "error_uri":uri})), expected);
        }
    }

    #[test]
    fn needs_refresh_respects_lead() {
        let now = 1_000_000i64;
        let lead = Duration::from_secs(300);
        // Expires in 200s (< lead) → refresh now.
        assert!(needs_refresh(Some(now + 200), lead, now));
        // Expires in 1h → not yet.
        assert!(!needs_refresh(Some(now + 3600), lead, now));
        // Unknown expiry → don't proactively refresh.
        assert!(!needs_refresh(None, lead, now));
    }

    #[test]
    fn parse_refresh_ok_and_err() {
        let v = serde_json::json!({"access_token":"a","refresh_token":"r","expires_in":3600});
        let t = parse_refresh_response(&v).unwrap();
        assert_eq!(t.access_token, "a");
        assert_eq!(t.refresh_token.as_deref(), Some("r"));
        assert!(t.expires_at.is_some());

        let bad = serde_json::json!({"error":"invalid_grant"});
        assert!(parse_refresh_response(&bad).is_err());
    }

    /// A real `oauth/profile` body, read off a production account on
    /// 2026-08-17. This is the account whose Max 20× subscription was being
    /// metered as an unknown plan — 220k tokens per five hours against a real
    /// allowance twenty times that — because the token exchange says none of
    /// this and nothing else was ever asked.
    fn real_profile() -> serde_json::Value {
        serde_json::json!({
            "account": {
                "uuid": "…", "full_name": "oh", "display_name": "oh",
                "email": "…", "has_claude_max": true, "has_claude_pro": false,
                "created_at": "2025-08-02T01:13:56.169093Z"
            },
            "organization": {
                "uuid": "…", "name": "…'s Organization",
                "organization_type": "claude_max",
                "billing_type": "stripe_subscription",
                "rate_limit_tier": "default_claude_max_20x",
                "seat_tier": null, "has_extra_usage_enabled": true,
                "subscription_status": "active"
            },
            "application": { "name": "Claude Code", "slug": "claude-code" }
        })
    }

    #[test]
    fn the_profile_sizes_the_subscription_the_token_exchange_would_not() {
        let plan = claude_plan_from_profile(&real_profile()).unwrap();
        assert_eq!(plan, "max20");
        assert_eq!(plan_window_cap(Provider::Claude, Some(&plan)), 4_400_000);
        // What it was doing before anyone asked.
        assert_eq!(plan_window_cap(Provider::Claude, None), 220_000);
    }

    #[test]
    fn every_tier_anthropic_publishes_lands_on_its_own_cap() {
        let with_tier = |tier: &str| {
            let body = serde_json::json!({ "organization": { "rate_limit_tier": tier } });
            claude_plan_from_profile(&body)
        };
        assert_eq!(with_tier("default_claude_max_20x").as_deref(), Some("max20"));
        assert_eq!(with_tier("default_claude_max_5x").as_deref(), Some("max5"));
        assert_eq!(with_tier("default_claude_pro").as_deref(), Some("pro"));
        assert_eq!(with_tier("default_claude_team").as_deref(), Some("team"));
        // Max 5× is the 2.2M estimate, not the 20× one.
        assert_eq!(plan_window_cap(Provider::Claude, Some("max5")), 2_200_000);
        assert_eq!(plan_window_cap(Provider::Claude, Some("team")), 1_500_000);
        assert_eq!(plan_window_cap(Provider::Claude, Some("pro")), 1_100_000);
    }

    /// The coarser fields are read only when the precise one says nothing, and
    /// they resolve *downward*: `claude_max` without a multiple is priced as
    /// the 5× tier. Declaring supply an upstream will refuse costs this device
    /// its reputation; declaring less than it has costs one offer.
    #[test]
    fn a_plan_without_its_multiple_is_sized_conservatively() {
        let kind_only = serde_json::json!({ "organization": { "organization_type": "claude_max" } });
        assert_eq!(claude_plan_from_profile(&kind_only).as_deref(), Some("max"));
        assert_eq!(plan_window_cap(Provider::Claude, Some("max")), 2_200_000);

        let flags_only = serde_json::json!({ "account": { "has_claude_max": true } });
        assert_eq!(claude_plan_from_profile(&flags_only).as_deref(), Some("max"));
        let pro_flag = serde_json::json!({ "account": { "has_claude_pro": true, "has_claude_max": false } });
        assert_eq!(claude_plan_from_profile(&pro_flag).as_deref(), Some("pro"));
    }

    /// A tier string we have never seen must not be guessed at. Passing it
    /// through verbatim would let an unrelated substring decide the cap — a
    /// hypothetical `claude_promo_trial` matching `contains("pro")` and sizing
    /// a trial like a Pro subscription.
    #[test]
    fn an_unknown_tier_falls_through_rather_than_matching_by_accident() {
        let odd = serde_json::json!({
            "organization": { "rate_limit_tier": "something_new", "organization_type": "claude_max" }
        });
        assert_eq!(claude_plan_from_profile(&odd).as_deref(), Some("max"), "the coarser field decides");
        let nothing = serde_json::json!({ "organization": { "rate_limit_tier": "something_new" } });
        assert_eq!(claude_plan_from_profile(&nothing), None);
        assert_eq!(claude_plan_from_profile(&serde_json::json!({})), None);
    }

    /// The token exchange's response has the same `account`/`organization`
    /// shape, so it is worth reading before spending a request on the profile —
    /// on the accounts where it happens to be populated, that is one fewer call.
    #[test]
    fn a_token_response_carrying_the_same_fields_is_read_the_same_way() {
        let tokens = serde_json::json!({
            "access_token": "…", "expires_in": 3600,
            "account": { "email_address": "…", "uuid": "…" },
            "organization": { "uuid": "…", "rate_limit_tier": "default_claude_max_5x" }
        });
        assert_eq!(claude_plan_from_profile(&tokens).as_deref(), Some("max5"));
    }

    /// Asking for the model list as one version and then serving the models it
    /// returns as another is how a lane advertises a slug the upstream will
    /// refuse it — so the two numbers are one number.
    #[test]
    fn the_codex_user_agent_claims_the_version_the_model_list_was_asked_for() {
        assert_eq!(
            asale_protocol::spec(Provider::Codex).user_agent,
            format!("codex_cli_rs/{CODEX_CLIENT_VERSION}"),
        );
    }
}

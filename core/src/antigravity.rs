//! Antigravity's OAuth control plane and inference envelope.
//! Protocol reference: CLIProxyAPI's Antigravity authenticator and executor.
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::time::Duration;

pub const INFERENCE: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal";
/// Floor and fallback Hub release: Cloud Code refuses newer models to older
/// clients, and a stale manifest must never downgrade the advertised build.
const DEFAULT_VERSION: &str = "2.37.0";
const MANIFEST_URL: &str =
    "https://antigravity-hub-auto-updater-974169037036.us-central1.run.app/manifest/latest-arm64-mac.yml";
const VERSION_TTL: Duration = Duration::from_secs(6 * 3600);

/// Changelists belong to specific Hub releases. An unmapped release falls back
/// to the highest mapped (version, cl) pair, so the UA never omits `cl=` nor
/// pairs a newer version with an older build's changelist.
const CHANGELISTS: [(&str, &str); 12] = [
    ("2.23.0", "998057262"),
    ("2.24.0", "1000335682"),
    ("2.29.0", "1013060670"),
    ("2.32.1", "1021296516"),
    ("2.32.2", "1022991777"),
    ("2.33.0", "1023160026"),
    ("2.34.0", "1026637980"),
    ("2.35.0", "1028447422"),
    ("2.35.1", "1029194470"),
    ("2.35.2", "1029311855"),
    ("2.36.0", "1031268331"),
    ("2.37.0", "1033035865"),
];

static LATEST: std::sync::RwLock<Option<(String, std::time::Instant)>> = std::sync::RwLock::new(None);

fn semver(v: &str) -> Option<[u64; 3]> {
    let mut out = [0u64; 3];
    let mut parts = v.split('.');
    for slot in &mut out {
        let p = parts.next()?;
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *slot = p.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}

fn clamp_floor(v: &str) -> &str {
    match (semver(v), semver(DEFAULT_VERSION)) {
        (Some(got), Some(floor)) if got >= floor => v,
        _ => DEFAULT_VERSION,
    }
}

/// The (version, changelist) pair a Hub at `version` would advertise.
fn resolve(version: &str) -> (&'static str, &'static str) {
    let version = clamp_floor(version);
    if let Some(&(v, cl)) = CHANGELISTS.iter().find(|(v, _)| *v == version) {
        return (v, cl);
    }
    CHANGELISTS
        .iter()
        .copied()
        .max_by_key(|(v, _)| semver(v).unwrap_or_default())
        .unwrap_or((DEFAULT_VERSION, "1033035865"))
}

/// The cached manifest version while fresh, else the fallback.
fn latest_version() -> String {
    if let Some(v) = std::env::var("ASALE_ANTIGRAVITY_VERSION").ok().filter(|v| semver(v).is_some()) {
        return v;
    }
    if let Ok(guard) = LATEST.read() {
        if let Some((v, at)) = guard.as_ref() {
            if at.elapsed() < VERSION_TTL {
                return v.clone();
            }
        }
    }
    option_env!("ASALE_ANTIGRAVITY_VERSION")
        .filter(|v| semver(v).is_some())
        .unwrap_or(DEFAULT_VERSION)
        .into()
}

pub fn user_agent() -> String {
    let (version, cl) = resolve(&latest_version());
    format!("antigravity/hub/{version} (aidev_client; os_type=darwin; arch=arm64; cl={cl})")
}

fn manifest_version(raw: &str) -> Option<String> {
    raw.lines().find_map(|line| {
        let rest = line.strip_prefix("version:")?;
        let v = rest.trim().trim_matches(|c| c == '\'' || c == '"').trim();
        semver(v).map(|_| v.to_string())
    })
}

async fn fetch_manifest_version(http: &reqwest::Client) -> anyhow::Result<String> {
    let resp = http
        .get(MANIFEST_URL)
        .header("user-agent", "electron-builder")
        .header("cache-control", "no-cache")
        .timeout(Duration::from_secs(10))
        .send()
        .await?;
    if resp.status() != reqwest::StatusCode::OK {
        anyhow::bail!("Hub updater manifest returned status {}", resp.status());
    }
    let mut raw = Vec::with_capacity(4096);
    let mut resp = resp;
    while let Some(chunk) = resp.chunk().await? {
        let room = 4096 - raw.len();
        raw.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if raw.len() >= 4096 {
            break;
        }
    }
    manifest_version(&String::from_utf8_lossy(&raw))
        .ok_or_else(|| anyhow::anyhow!("Hub updater manifest has no valid version"))
}

/// One refresh. A failure keeps a still-fresh cached value and otherwise lets
/// it lapse to the fallback.
pub async fn refresh_version(http: &reqwest::Client) {
    match fetch_manifest_version(http).await {
        Ok(v) => {
            let v = clamp_floor(&v).to_string();
            tracing::info!(version = %v, "fetched latest Antigravity Hub version");
            if let Ok(mut guard) = LATEST.write() {
                *guard = Some((v, std::time::Instant::now()));
            }
        }
        Err(e) => tracing::debug!("Antigravity Hub version refresh failed: {e}"),
    }
}

/// Refreshes the advertised Hub version every 3 hours for the daemon's life,
/// off the request path so no generation waits on the manifest.
pub fn spawn_version_updater() {
    tokio::spawn(async {
        let mut tick = tokio::time::interval(VERSION_TTL / 2);
        loop {
            tick.tick().await;
            refresh_version(&crate::http::upstream()).await;
        }
    });
}

// ── OAuth（token 交换 / 刷新） ───────────────────────────────────────────────
//
// 与 CLIProxyAPI 一致：Google token 端点不带 Antigravity UA，而是 Go 标准库默认的
// `Go-http-client/1.1`（Go 那边专门给 OAuth 用 HTTP/1.1、无 ALPN 的客户端；我们的
// reqwest 没开 http2，线上本来就是 1.1）。

pub const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
pub const USERINFO_ENDPOINT: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
/// OAuth 请求的 User-Agent（Go net/http 默认值）。
pub const OAUTH_USER_AGENT: &str = "Go-http-client/1.1";

/// 读响应体，最多 `cap` 字节；超出时第二个值为 true（多读 1 字节判断）。
pub async fn read_capped(mut resp: reqwest::Response, cap: usize) -> anyhow::Result<(Vec<u8>, bool)> {
    let mut raw = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let room = cap + 1 - raw.len();
        raw.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if raw.len() > cap {
            raw.truncate(cap);
            return Ok((raw, true));
        }
    }
    Ok((raw, false))
}

/// 用 refresh token 换 access token（Go `refreshTokenSingleFlight`）。
///
/// - 非 2xx：refresh token 作废类错误返回 [`TerminalGrant`]（调用方据此按 auth
///   暂停账号），其余返回格式化后的错误体；
/// - 2xx 里夹带 in-band RPC 错误、access_token 为空、expires_in ≤ 0 都算失败；
/// - expires_in 上限 86400 秒；没回新 refresh token 时沿用旧的。
///
/// [`TerminalGrant`]: crate::antigravity_error::TerminalGrant
pub async fn refresh_token(
    http: &reqwest::Client,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> anyhow::Result<crate::discovery::RefreshedToken> {
    refresh_token_at(http, TOKEN_ENDPOINT, client_id, client_secret, refresh_token).await
}

pub(crate) async fn refresh_token_at(
    http: &reqwest::Client,
    endpoint: &str,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> anyhow::Result<crate::discovery::RefreshedToken> {
    use crate::antigravity_error as ae;
    let form = [
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
    ];
    let requested_at = now_secs();
    let resp = http
        .post(endpoint)
        .header("user-agent", OAUTH_USER_AGENT)
        .form(&form)
        .timeout(Duration::from_secs(30))
        .send()
        .await?;
    let status = resp.status().as_u16();
    let (body, overflow) = read_capped(resp, ae::MAX_AUTH_RESPONSE_BYTES).await?;
    if overflow {
        anyhow::bail!("antigravity token refresh response exceeded size limit");
    }
    if !(200..300).contains(&status) {
        if let Some(code) = ae::terminal_grant_error(status, &body) {
            return Err(ae::TerminalGrant { code, detail: ae::format_oauth_error_body(&body) }.into());
        }
        let detail = ae::format_oauth_error_body(&body);
        let detail = if detail.is_empty() { format!("antigravity token refresh failed with status {status}") } else { detail };
        if status == 403 {
            anyhow::bail!(
                "antigravity token endpoint refused the request (HTTP 403: {detail}). \
                 If this is a region block, set {} to a reachable proxy and restart the daemon.",
                crate::http::PROXY_ENV
            );
        }
        anyhow::bail!("antigravity token refresh failed (HTTP {status}): {detail}");
    }
    if let Some(rpc) = ae::parse_in_band(&body) {
        anyhow::bail!(
            "antigravity token refresh returned in-band error (HTTP {}): {}",
            ae::map_rpc_status(rpc.code, &rpc.status),
            ae::format_oauth_error_body(&body)
        );
    }
    let v: Value = serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("antigravity token refresh: invalid token response"))?;
    let access = v.get("access_token").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if access.is_empty() {
        anyhow::bail!("antigravity token refresh returned empty access_token");
    }
    let expires_in = v.get("expires_in").and_then(Value::as_i64).unwrap_or(0);
    if expires_in <= 0 {
        anyhow::bail!("antigravity token refresh returned non-positive expires_in");
    }
    let expires_in = expires_in.min(ae::MAX_EXPIRES_IN_SECS);
    let rotated = v.get("refresh_token").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    Ok(crate::discovery::RefreshedToken {
        access_token: access,
        refresh_token: Some(rotated.unwrap_or(refresh_token).to_string()),
        // 以发请求的时刻起算（Go 记 requestedAt），宁早勿晚。
        expires_at: Some(requested_at + expires_in),
    })
}

/// 授权码换 token（Go `ExchangeCodeForTokensWithPKCE`）：非 2xx 报
/// `antigravity token exchange: request failed: status N: <摘要>`，摘要已脱敏。
pub async fn exchange_code(
    http: &reqwest::Client,
    endpoint: &str,
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> anyhow::Result<Value> {
    use crate::antigravity_error as ae;
    let mut form = vec![
        ("code", code),
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("redirect_uri", redirect_uri),
        ("grant_type", "authorization_code"),
    ];
    let verifier = code_verifier.trim();
    if !verifier.is_empty() {
        form.push(("code_verifier", verifier));
    }
    let resp = http
        .post(endpoint)
        .header("user-agent", OAUTH_USER_AGENT)
        .form(&form)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("antigravity token exchange: execute request: {e}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let (body, overflow) = read_capped(resp, ae::MAX_AUTH_ERROR_MESSAGE_BYTES).await.unwrap_or_default();
        let detail = if overflow { "truncated response body".to_string() } else { ae::format_oauth_error_body(&body) };
        if detail.is_empty() {
            anyhow::bail!("antigravity token exchange: request failed: status {status}");
        }
        anyhow::bail!("antigravity token exchange: request failed: status {status}: {detail}");
    }
    let (body, overflow) = read_capped(resp, ae::MAX_AUTH_RESPONSE_BYTES)
        .await
        .map_err(|e| anyhow::anyhow!("antigravity token exchange: read response: {e}"))?;
    if overflow {
        anyhow::bail!("antigravity token exchange: read response: response exceeded size limit");
    }
    serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("antigravity token exchange: invalid token response"))
}

/// 登录身份（Go `FetchLoginIdentity`）：要求 2xx、邮箱已验证、`id` 为 1–128 位数字。
pub async fn fetch_login_identity(http: &reqwest::Client, endpoint: &str, access_token: &str) -> anyhow::Result<(String, String)> {
    let access_token = access_token.trim();
    if access_token.is_empty() {
        anyhow::bail!("antigravity userinfo: missing access token");
    }
    let resp = http
        .get(endpoint)
        .header("user-agent", user_agent())
        .bearer_auth(access_token)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("antigravity userinfo: execute request: {e}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        // 登录路径与 Go 一致不带错误体（includeDiagnostic=false）。
        anyhow::bail!("antigravity userinfo: request failed: status {status}");
    }
    let (body, overflow) = read_capped(resp, crate::antigravity_error::MAX_AUTH_RESPONSE_BYTES).await?;
    if overflow {
        anyhow::bail!("antigravity userinfo: response exceeded size limit");
    }
    let v: Value = serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("antigravity userinfo: invalid response"))?;
    login_identity(&v)
}

/// 从 userinfo 响应里取 (email, subject)；先校验邮箱，再校验已验证+数字 id（与 Go 顺序一致）。
pub fn login_identity(v: &Value) -> anyhow::Result<(String, String)> {
    let email = normalize_email(v.get("email").and_then(Value::as_str).unwrap_or(""));
    if email.is_empty() {
        anyhow::bail!("antigravity userinfo: missing or invalid email");
    }
    let verified = v.get("verified_email").and_then(Value::as_bool) == Some(true);
    let id = v.get("id").and_then(Value::as_str).unwrap_or("");
    let valid_id = (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit());
    if !verified || !valid_id {
        anyhow::bail!("antigravity userinfo: response lacks a verified account identity");
    }
    Ok((email, id.to_string()))
}

/// Go `NormalizeCredentialEmail`：单个 `@`、可打印 ASCII、无路径/通配字符、≤240 字节，
/// 否则返回空。`mail.ParseAddress` 的完整语法只近似为 local@domain 两段非空。
pub fn normalize_email(email: &str) -> String {
    if email.chars().any(char::is_control) {
        return String::new();
    }
    let email = email.trim();
    if email.len() > 240
        || email.matches('@').count() != 1
        || email.contains("..")
        || email.chars().any(|c| "/\\:*?\"<>|".contains(c))
        || email.bytes().any(|b| !(b'!'..=b'~').contains(&b))
    {
        return String::new();
    }
    match email.split_once('@') {
        Some((local, domain)) if !local.is_empty() && !domain.is_empty() && !local.starts_with('.') && !local.ends_with('.') && !domain.starts_with('.') && !domain.ends_with('.') => email.to_string(),
        _ => String::new(),
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Account {
    pub project: String,
    pub models: Vec<String>,
    /// Retired ids the catalog still answers for (`deprecatedModelIds`), each
    /// resolved through the reroute chain to a model in `models`. Old ids are
    /// sold under their own market id but sent upstream as the target.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub deprecated: std::collections::BTreeMap<String, String>,
}

impl Account {
    /// Every id the account can serve: its live models plus rerouted old ids.
    pub fn served_ids(&self) -> Vec<String> {
        let mut ids = self.models.clone();
        ids.extend(self.deprecated.keys().cloned());
        ids
    }

    /// The id to send upstream for `id` (old ids go to their reroute target).
    pub fn upstream_id<'a>(&'a self, id: &'a str) -> &'a str {
        self.deprecated.get(id).map_or(id, String::as_str)
    }
}

pub const VERIFICATION_DIAGNOSTIC: &str = "403 Verify your account to continue.";
pub const TOS_DIAGNOSTIC: &str = "403 reason=tos_violation";

#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub detail: String,
    pub reset_at: Option<i64>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Antigravity returned {}: {}", self.status, self.detail)
    }
}
impl std::error::Error for ApiError {}

async fn call(
    http: &reqwest::Client,
    base: &str,
    method: &str,
    token: &str,
    body: Value,
) -> anyhow::Result<Value> {
    let url = format!("{base}:{method}");
    request_json(http.post(&url).json(&body), method, &url, token).await
}

async fn request_json(
    request: reqwest::RequestBuilder,
    method: &str,
    url: &str,
    token: &str,
) -> anyhow::Result<Value> {
    let resp = request
        .bearer_auth(token)
        .header("user-agent", user_agent())
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|error| {
            let cause = if error.is_timeout() {
                "request timed out"
            } else if error.is_connect() {
                "could not establish a connection"
            } else {
                "could not send the request"
            };
            anyhow::anyhow!("{method} at {url}: {cause}")
        })?;
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.bytes().await?;
    if !status.is_success() {
        let detail = String::from_utf8_lossy(&bytes).into_owned();
        // Retry-After and every Google RPC delay the body carries (RetryInfo,
        // ErrorInfo quotaResetDelay, "reset after 1h2m3s" in the message), the
        // longest winning — the same reading inference applies.
        let reset_at = matches!(status.as_u16(), 429 | 503)
            .then(|| crate::antigravity_error::max_retry_delay(Some(&headers), &bytes, std::time::SystemTime::now()))
            .flatten()
            .map(|wait| unix_now().saturating_add((wait.as_secs() + u64::from(wait.subsec_nanos() > 0)).min(i64::MAX as u64) as i64));
        return Err(ApiError { status: status.as_u16(), reset_at, detail }.into());
    }
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|error| anyhow::anyhow!("Antigravity {method} returned invalid JSON: {error}"))?;
    anyhow::ensure!(
        value.get("error").is_none(),
        "Antigravity {method} returned an error: {value}"
    );
    Ok(value)
}

pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64)
}


const PROJECT_FIELDS: [&str; 4] = [
    "cloudaicompanionProject",
    "cloudaicompanion_project",
    "projectId",
    "project",
];

fn project_text(field: &Value) -> Option<&str> {
    field.as_str().or_else(|| field["id"].as_str())
}

fn project(value: &Value) -> Option<String> {
    PROJECT_FIELDS
        .iter()
        .filter_map(|key| value.get(key))
        .find_map(|field| project_text(field).and_then(project_id).map(str::to_owned))
}

/// Describe unsuccessful lookup without copying account data into login errors.
fn missing_project_shape(value: &Value) -> &'static str {
    for key in PROJECT_FIELDS {
        let Some(field) = value.get(key).filter(|field| !field.is_null()) else {
            continue;
        };
        match project_text(field) {
            Some(id) if id.trim().is_empty() => continue,
            Some(_) => return "unusable-id",
            None if field.as_object().is_some_and(|fields| fields.is_empty()) => continue,
            None => return "unrecognized-field-format",
        }
    }
    if PROJECT_FIELDS.iter().any(|key| value.get(key).is_some()) {
        "empty"
    } else {
        "missing"
    }
}

pub fn project_id(value: &str) -> Option<&str> {
    let value = value.trim_matches(' ');
    let id = match value.split_once('/') {
        Some((prefix, id)) if prefix.eq_ignore_ascii_case("projects") => id,
        _ => value,
    };
    (!id.is_empty()
        && !id.contains('/')
        && !id.chars().any(|c| c.is_whitespace() || c.is_control())
        && ![
            "default-cli-project",
            "outside-of-project",
            "agy-sobi-project",
        ]
        .iter()
        .any(|placeholder| id.eq_ignore_ascii_case(placeholder)))
    .then_some(id)
}

fn onboarding_base(loaded: &Value) -> Option<String> {
    ["endpointUrl", "endpoint_url"]
        .into_iter()
        .filter_map(|key| loaded[key].as_str())
        .find_map(|raw| {
            // The OAuth bearer token may only go to a Google API HTTPS origin.
            // Validate the raw authority before URL normalization and rebuild
            // the API path ourselves.
            let (scheme, authority) = raw
                .trim_matches(' ')
                .trim_end_matches('/')
                .split_once("://")?;
            let host = authority
                .strip_suffix(":443")
                .unwrap_or(authority)
                .to_ascii_lowercase();
            if !scheme.eq_ignore_ascii_case("https")
                || !host.ends_with(".googleapis.com")
                || host.len() > 253
                || !host.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
            {
                return None;
            }
            Some(format!("https://{host}/v1internal"))
        })
}

/// A bare GCP project id as a fresh login may persist it (Go `ValidLoginProjectID`):
/// `^[a-z][a-z0-9-]{4,28}[a-z0-9]$`, minus the shared placeholder projects.
pub fn valid_login_project_id(id: &str) -> bool {
    let b = id.as_bytes();
    !matches!(id, "default-cli-project" | "outside-of-project" | "agy-sobi-project")
        && (6..=30).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && matches!(b[b.len() - 1], b'a'..=b'z' | b'0'..=b'9')
        && b.iter().all(|&c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

/// Tier, region and reason ids upstream may hand back (`^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$`).
fn valid_metadata_id(id: &str) -> bool {
    let b = id.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn login_tier_of<'a>(loaded: &'a Value, keys: [&str; 2]) -> Option<&'a str> {
    keys.into_iter()
        .filter_map(|key| loaded.get(key).filter(|tier| tier.is_object()))
        .find_map(|tier| tier["id"].as_str().filter(|id| valid_metadata_id(id)))
}

/// The tier a fresh login onboards and is judged under (Go `loginTierID`):
/// paid, then current, then the allowed tier flagged default with a JSON `true`.
/// Ids are taken verbatim; one outside the metadata alphabet is no tier at all.
fn login_tier(loaded: &Value) -> Option<&str> {
    login_tier_of(loaded, ["paidTier", "paid_tier"])
        .or_else(|| login_tier_of(loaded, ["currentTier", "current_tier"]))
        .or_else(|| {
            ["allowedTiers", "allowed_tiers"]
                .into_iter()
                .filter_map(|key| loaded[key].as_array())
                .flatten()
                .filter(|tier| tier["isDefault"] == true || tier["is_default"] == true)
                .find_map(|tier| tier["id"].as_str().filter(|id| valid_metadata_id(id)))
        })
}

/// The tier a returning account onboards under (Go `defaultAntigravityTierID`):
/// never empty, because re-discovery must not fail on missing metadata.
fn default_tier(loaded: &Value) -> &str {
    loaded["allowedTiers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tier| tier["isDefault"] == true)
        .chain(std::iter::once(&loaded["currentTier"]))
        .find_map(|tier| tier["id"].as_str().map(str::trim).filter(|id| !id.is_empty()))
        .unwrap_or("free-tier")
}

const DENIAL_REASONS: [&str; 9] = [
    "DASHER_USER",
    "INELIGIBLE_ACCOUNT",
    "NON_USER_ACCOUNT",
    "RESTRICTED_AGE",
    "RESTRICTED_NETWORK",
    "UNKNOWN_LOCATION",
    "UNSUPPORTED_CLIENT",
    "UNSUPPORTED_LOCATION",
    "VALIDATION_REQUIRED",
];

/// Go `validateLoginEligibility`: fail closed on anything but an understood
/// denial of some *other* tier than the one this login will use.
fn check_eligibility(value: &Value, selected: Option<&str>) -> anyhow::Result<()> {
    if ["projectValidationError", "project_validation_error"]
        .iter()
        .any(|key| value.get(key).is_some_and(|v| !v.is_null()))
    {
        anyhow::bail!("Antigravity rejected project validation");
    }
    for key in ["ineligibleTiers", "ineligible_tiers"] {
        // Present means present: a JSON null list is as malformed as a string.
        let Some(raw) = value.get(key) else { continue };
        let tiers = raw
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("Antigravity returned a malformed ineligible tier list"))?;
        for tier in tiers {
            let mut id = "";
            for field in ["tierId", "tier_id"] {
                let Some(raw) = tier.get(field) else { continue };
                match raw.as_str() {
                    Some(text) if valid_metadata_id(text) && (id.is_empty() || id == text) => id = text,
                    _ => anyhow::bail!("Antigravity returned a malformed ineligible tier ID"),
                }
            }
            let selected = selected.unwrap_or("");
            if selected.is_empty() || id.is_empty() || id.eq_ignore_ascii_case(selected) {
                let code = tier["reasonCode"].as_str().or_else(|| tier["reason_code"].as_str());
                let message = tier["reasonMessage"].as_str().or_else(|| tier["reason_message"].as_str());
                match (code.filter(|c| valid_metadata_id(c)), message.map(str::trim).filter(|m| !m.is_empty())) {
                    (Some(code), Some(message)) => anyhow::bail!("{code}: {message}"),
                    (Some(code), None) => anyhow::bail!("{code}: Account, tier or region is not eligible"),
                    _ => anyhow::bail!("Antigravity rejected account, tier or region eligibility"),
                }
            }
            // Only an understood denial of another tier can be ignored.
            let mut reason = "";
            for field in ["reasonCode", "reason_code"] {
                let Some(raw) = tier.get(field) else { continue };
                let code = raw.as_str().unwrap_or("");
                if !DENIAL_REASONS.contains(&code) || (!reason.is_empty() && code != reason) {
                    anyhow::bail!("Antigravity returned an unrecognized ineligible tier reason code");
                }
                reason = code;
            }
            anyhow::ensure!(!reason.is_empty(), "Antigravity returned an ineligible tier without a reason code");
        }
    }
    Ok(())
}

async fn load_code_assist(
    http: &reqwest::Client,
    control: &str,
    token: &str,
    project: Option<&str>,
) -> anyhow::Result<Value> {
    let mut body = json!({"metadata":{"ideType":"ANTIGRAVITY"}, "mode":"FULL_ELIGIBILITY_CHECK"});
    if let Some(project) = project.and_then(project_id) {
        body["cloudaicompanionProject"] = json!(project);
    }
    call(http, control, "loadCodeAssist", token, body).await
}

const PROJECT_NOT_FOUND: &str = "Antigravity project id not found";

/// Go `fetchProject`. A fresh `login` is judged strictly (eligibility, project
/// id shape, a second project-bound eligibility pass); re-discovery of an
/// already-connected account only needs a project to bill against.
async fn resolve_project_at(
    http: &reqwest::Client,
    control: &str,
    inference: &str,
    token: &str,
    login: bool,
) -> anyhow::Result<String> {
    let loaded = load_code_assist(http, control, token, None).await?;
    let tier = if login {
        let tier = login_tier(&loaded);
        check_eligibility(&loaded, tier)?;
        tier
    } else {
        Some(default_tier(&loaded))
    };
    if let Some(id) = project(&loaded) {
        anyhow::ensure!(!login || valid_login_project_id(&id), PROJECT_NOT_FOUND);
        if !login || login_tier_of(&loaded, ["paidTier", "paid_tier"]).is_some() {
            return Ok(id);
        }
        // No paid tier yet: ask again bound to the project, which is where a
        // project-scoped denial shows up.
        let second = load_code_assist(http, control, token, Some(&id)).await?;
        let second_tier = login_tier(&second).or(tier);
        if second_tier != tier {
            check_eligibility(&loaded, second_tier)?;
        }
        check_eligibility(&second, second_tier)?;
        return match project(&second) {
            Some(other) if other != id => {
                anyhow::bail!("Antigravity project discovery returned inconsistent projects")
            }
            _ => Ok(id),
        };
    }
    let tier =
        tier.ok_or_else(|| anyhow::anyhow!("Antigravity returned no eligible onboarding tier"))?;
    let routed = onboarding_base(&loaded);
    let id = tokio::time::timeout(Duration::from_secs(30), async {
        let base = routed.as_deref().unwrap_or(inference);
        let operation = onboard(http, base, inference, token, tier).await?;
        if let Some(id) = project(&operation["response"]).or_else(|| project(&operation)) {
            return Ok(id);
        }
        // The completed operation can omit the project. Read it from account
        // state once without submitting a second onboarding operation.
        let reloaded = load_code_assist(http, control, token, None).await?;
        if login {
            let reloaded_tier = login_tier(&reloaded).unwrap_or(tier);
            check_eligibility(&loaded, Some(reloaded_tier))?;
            check_eligibility(&reloaded, Some(reloaded_tier))?;
        }
        project(&reloaded).ok_or_else(|| anyhow::anyhow!(
            "Google returned no Antigravity project after onboarding (eligibility: {}, operation response: {}, operation: {}, recheck: {}). Try sending a message in Google Antigravity with the same account, then reconnect in Asale.",
            missing_project_shape(&loaded),
            missing_project_shape(&operation["response"]),
            missing_project_shape(&operation),
            missing_project_shape(&reloaded),
        ))
    })
    .await
    .map_err(|_| anyhow::anyhow!("Antigravity onboarding timed out"))??;
    anyhow::ensure!(!login || valid_login_project_id(&id), PROJECT_NOT_FOUND);
    Ok(id)
}

fn onboard_poll_url(base: &str, name: &str) -> anyhow::Result<String> {
    let name = name.trim().trim_start_matches('/');
    let path = name.strip_prefix("v1internal/").unwrap_or(name);
    anyhow::ensure!(
        path.starts_with("operations/")
            && path.len() <= 512
            && path.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_.:~".contains(&c))
            }),
        "Antigravity returned an invalid onboarding operation name"
    );
    Ok(format!("{base}/{path}"))
}

async fn onboard(
    http: &reqwest::Client,
    mut base: &str,
    fallback: &str,
    token: &str,
    tier: &str,
) -> anyhow::Result<Value> {
    let body = json!({"tierId":tier, "metadata":{"ideType":"ANTIGRAVITY"}});
    let mut operation = match call(http, base, "onboardUser", token, body.clone()).await {
        Err(error)
            if base != fallback
                && error
                    .downcast_ref::<ApiError>()
                    .is_some_and(|e| matches!(e.status, 404 | 405 | 501)) =>
        {
            base = fallback;
            call(http, base, "onboardUser", token, body).await?
        }
        result => result?,
    };
    if operation["done"] != true {
        let name = operation["name"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Antigravity returned no onboarding operation name"))?;
        let url = onboard_poll_url(base, name)?;
        while operation["done"] != true {
            tokio::time::sleep(Duration::from_secs(1)).await;
            operation = request_json(http.get(&url), "poll onboarding", &url, token).await?;
        }
    }
    Ok(operation)
}

/// Periodic re-discovery of a connected account's project and model catalog.
pub async fn discover(http: &reqwest::Client, token: &str) -> anyhow::Result<Account> {
    discover_at(http, INFERENCE, INFERENCE, token, false).await
}

/// First discovery for a new login: eligibility and project id are judged
/// strictly before the account is stored.
pub async fn discover_login(http: &reqwest::Client, token: &str) -> anyhow::Result<Account> {
    discover_at(http, INFERENCE, INFERENCE, token, true).await
}

/// Read model quotas for the already verified Antigravity project.
pub async fn model_quota(http: &reqwest::Client, token: &str, project: &str) -> anyhow::Result<Value> {
    let project = project_id(project).ok_or_else(|| anyhow::anyhow!("missing verified Antigravity project"))?;
    call(http, INFERENCE, "retrieveUserQuota", token, json!({"project": project})).await
}

/// Read account metadata for the project already used by this account.
pub async fn account_profile(http: &reqwest::Client, token: &str, project: &str) -> anyhow::Result<Value> {
    let id = project_id(project).ok_or_else(|| anyhow::anyhow!("missing verified Antigravity project"))?;
    let profile = load_code_assist(http, INFERENCE, token, Some(id)).await?;
    anyhow::ensure!(self::project(&profile).is_none_or(|reported| reported == id), "Antigravity returned a different project");
    Ok(profile)
}

/// Verify inference on the same model and route used for a sale.
pub async fn check_generation(http: &reqwest::Client, token: &str, project: &str, model: &str) -> anyhow::Result<()> {
    let body = json!({
        "contents": [{"role": "user", "parts": [{"text": "Reply with exactly one word: ok"}]}],
        "generationConfig": {"maxOutputTokens": 512}
    });
    let wrapped = request(&serde_json::to_vec(&body)?, model, project, &uuid::Uuid::new_v4().to_string())?;
    let url = url(false);
    let value = request_json(http.post(&url).header("content-type", "application/json").body(wrapped),
        "generateContent", &url, token).await?;
    let value = value.get("response").unwrap_or(&value);
    anyhow::ensure!(has_visible_reply(value), "Antigravity returned no visible text");
    Ok(())
}

fn has_visible_reply(value: &Value) -> bool {
    value.pointer("/candidates/0/content/parts").and_then(Value::as_array)
        .is_some_and(|parts| parts.iter().any(|part| {
            part["thought"] != true && part["text"].as_str().is_some_and(|text| !text.trim().is_empty())
        }))
}

async fn discover_at(
    http: &reqwest::Client,
    control: &str,
    inference: &str,
    token: &str,
    login: bool,
) -> anyhow::Result<Account> {
    let project = resolve_project_at(http, control, inference, token, login).await?;
    let value = call(
        http,
        inference,
        "fetchAvailableModels",
        token,
        json!({"project":project}),
    )
    .await?;
    Ok(Account { project, ..catalog(&value)? })
}

/// Go `antigravityMaxCatalogModels` / `antigravityMaxModelIDBytes`.
const MAX_CATALOG_MODELS: usize = 1024;
const MAX_MODEL_ID_BYTES: usize = 256;

/// Orchestrator ids the catalog only lists for business credentials (Go
/// `addAntigravityCatalogModelInfos`); personal logins never register them.
const BUSINESS_ONLY_MODELS: [&str; 3] = [
    "gemini-pro-orchestrator",
    "gemini-pro-orchestrator-g1-pro",
    "gemini-flash-worker-agy",
];

/// Go `NormalizeAntigravityModelID`: trimmed, lower case, at most 256 bytes.
fn normalize_model_id(id: &str) -> Option<String> {
    let id = id.trim().to_lowercase();
    (!id.is_empty() && id.len() <= MAX_MODEL_ID_BYTES).then_some(id)
}

/// Go `validAntigravityCatalogID`: only `[a-z0-9._-]` ids are registered.
fn valid_catalog_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_' | b'.'))
}

fn models(value: &Value) -> anyhow::Result<Vec<String>> {
    Ok(catalog(value)?.models)
}

/// Parse `fetchAvailableModels` the way CLIProxyAPI registers it: a malformed
/// catalog is rejected as a whole, an id any spelling of which is unavailable
/// is withheld in every spelling, ids are case-folded, and retired ids are
/// kept only when their reroute chain lands on a model this account serves.
fn catalog(value: &Value) -> anyhow::Result<Account> {
    let malformed = |what: &str| anyhow::anyhow!("Antigravity returned a malformed model catalog ({what})");
    let map = value["models"]
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Antigravity returned no model catalog"))?;
    if map.len() > MAX_CATALOG_MODELS {
        return Err(malformed("too many models"));
    }
    let web_search = &value["webSearchModelIds"];
    if !web_search.is_null() {
        let items = web_search.as_array().ok_or_else(|| malformed("webSearchModelIds"))?;
        if items.len() > MAX_CATALOG_MODELS || items.iter().any(|item| !item.is_string()) {
            return Err(malformed("webSearchModelIds"));
        }
    }
    // asale also accepts the `models/` resource prefix some responses carry.
    let key = |id: &str| normalize_model_id(id.trim().trim_start_matches("models/"));
    // Go only reads flags off objects, so a non-object entry is not "denied";
    // it is simply not registered.
    let unavailable: std::collections::BTreeSet<String> = map
        .iter()
        .filter(|(_, entry)| entry.is_object() && !catalog_entry_available(entry))
        .filter_map(|(id, _)| key(id))
        .collect();
    let mut served = std::collections::BTreeSet::new();
    for (id, entry) in map {
        let Some(id) = key(id) else { continue };
        if !entry.is_object() || unavailable.contains(&id) || !valid_catalog_id(&id)
            || BUSINESS_ONLY_MODELS.contains(&id.as_str()) {
            continue;
        }
        served.insert(id);
    }
    let deprecated = deprecated_reroutes(value).ok_or_else(|| malformed("deprecatedModelIds"))?;
    let mut rerouted = std::collections::BTreeMap::new();
    for old in deprecated.keys() {
        if served.contains(old) || unavailable.contains(old) || !valid_catalog_id(old) {
            continue;
        }
        if let Some(target) = resolve_deprecated(&deprecated, old).filter(|t| served.contains(t)) {
            rerouted.insert(old.clone(), target);
        }
    }
    Ok(Account { project: String::new(), models: served.into_iter().collect(), deprecated: rerouted })
}

/// Go `parseAntigravityDeprecatedModels`: `None` when the field is malformed.
fn deprecated_reroutes(value: &Value) -> Option<std::collections::BTreeMap<String, String>> {
    let field = value.get("deprecatedModelIds").or_else(|| value.get("deprecated_model_ids"));
    let mut reroutes = std::collections::BTreeMap::new();
    let Some(field) = field.filter(|f| !f.is_null()) else { return Some(reroutes) };
    let map = field.as_object()?;
    if map.len() > MAX_CATALOG_MODELS {
        return None;
    }
    for (old, entry) in map {
        let (Some(old), Some(entry)) = (normalize_model_id(old), entry.as_object()) else { continue };
        let new = entry.get("newModelId").or_else(|| entry.get("new_model_id")).and_then(Value::as_str);
        let Some(new) = new.and_then(normalize_model_id).filter(|new| *new != old) else { continue };
        reroutes.insert(old, new);
    }
    Some(reroutes)
}

/// Go `ResolveDeprecatedModel`: follow the chain to its end; a cycle resolves
/// to nothing.
fn resolve_deprecated(reroutes: &std::collections::BTreeMap<String, String>, id: &str) -> Option<String> {
    let mut seen = std::collections::BTreeSet::from([id.to_owned()]);
    let mut current = reroutes.get(id)?.clone();
    loop {
        if !seen.insert(current.clone()) {
            return None;
        }
        match reroutes.get(&current) {
            Some(next) => current = next.clone(),
            None => return Some(current),
        }
    }
}

fn catalog_entry_available(entry: &Value) -> bool {
    let blocked = [
        "disabled",
        "isInternal",
        "is_internal",
        "internal",
        "internalOnly",
        "internal_only",
    ];
    let required = [
        "authorized",
        "available",
        "enabled",
        "isEnabled",
        "is_enabled",
        "public",
        "isPublic",
        "is_public",
    ];
    entry.is_object()
        && blocked
            .iter()
            .all(|key| entry[*key].is_null() || entry[*key] == false)
        && required
            .iter()
            .all(|key| entry[*key].is_null() || entry[*key] == true)
        && entry["visibility"].as_str().is_none_or(|visibility| {
            let visibility = visibility.trim();
            visibility.is_empty()
                || visibility.eq_ignore_ascii_case("public")
                || visibility.eq_ignore_ascii_case("authorized")
        })
}

pub fn url(stream: bool) -> String {
    format!(
        "{INFERENCE}:{}",
        if stream {
            "streamGenerateContent?alt=sse"
        } else {
            "generateContent"
        }
    )
}

const SKIP_SIGNATURE: &str = "skip_thought_signature_validator";
const STRUCTURED_PROMPT: &str =
    "You must format your entire response as valid JSON that conforms strictly to the following JSON schema:\n";
const MIN_CLAUDE_THINKING: i64 = 1024;
const SESSION_SALT: &[u8] = b"\x00asale:antigravity:session";

/// Antigravity fronts Anthropic models under bare family names too.
pub fn is_claude(model: &str) -> bool {
    let base = model.trim().to_ascii_lowercase();
    if base.contains("claude") || base.starts_with("anthropic/") || base.contains("/anthropic/") {
        return true;
    }
    let name = base.rsplit('/').next().unwrap_or(&base);
    ["fable-", "opus-", "sonnet-", "haiku-"]
        .iter()
        .any(|p| name.starts_with(p))
}

pub fn request(body: &[u8], model: &str, project: &str, task_id: &str) -> anyhow::Result<Vec<u8>> {
    request_capped(body, model, project, task_id, None)
}

/// Build the v1internal envelope. Mirrors CLIProxyAPI's request pipeline:
/// snake_case canonicalisation, structured-output prompting for models whose
/// bridge ignores response schemas, signature scrubbing (every signature a
/// buyer sends was minted for another account), tool schema cleaning,
/// Claude's VALIDATED tool mode and output/thinking limits.
pub fn request_capped(
    body: &[u8],
    model: &str,
    project: &str,
    task_id: &str,
    max_output: Option<i64>,
) -> anyhow::Result<Vec<u8>> {
    let mut inner: Value = serde_json::from_slice(body)?;
    let obj = inner
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("Antigravity request must be an object"))?;
    for key in ["model", "stream", "safetySettings", "safety_settings"] {
        obj.remove(key);
    }
    let model = model.trim_start_matches("models/");
    let lower = model.to_ascii_lowercase();
    let claude = is_claude(model);
    let pro_schema = claude || lower.contains("gemini-3-pro") || lower.contains("gemini-3.1-pro");
    canonicalize(obj);
    // Before system normalisation so the instruction joins the merged text.
    let structured = claude && prompts_structured_output(&lower) && rewrite_structured_output(obj);
    normalize_system(obj);
    normalize_contents(obj, claude);
    if let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            let Some(declarations) = tool
                .get_mut("functionDeclarations")
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            for declaration in declarations {
                let Some(fields) = declaration.as_object_mut() else {
                    continue;
                };
                let schema = fields
                    .remove("parametersJsonSchema")
                    .or_else(|| fields.remove("parameters"))
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({"type":"object"}));
                let mode = Schema { flatten_unions: claude, placeholder: pro_schema, response: false };
                fields.insert("parameters".into(), tool_schema(&schema, &schema, mode, 0)?);
                for key in ["response", "responseJsonSchema"] {
                    if let Some(schema) = fields.get(key).filter(|v| v.is_object()).cloned() {
                        let mode = Schema { flatten_unions: false, placeholder: false, response: true };
                        fields.insert(key.into(), tool_schema(&schema, &schema, mode, 0)?);
                    }
                }
            }
        }
    }
    if let Some(generation) = obj.get_mut("generationConfig").and_then(Value::as_object_mut) {
        for key in ["responseSchema", "responseJsonSchema"] {
            if let Some(schema) = generation.get(key).filter(|v| v.is_object()).cloned() {
                let mode = Schema { flatten_unions: false, placeholder: false, response: true };
                generation.insert(key.into(), tool_schema(&schema, &schema, mode, 0)?);
            }
        }
    }
    if claude && !structured {
        let none = obj
            .get("toolConfig")
            .and_then(|c| c.pointer("/functionCallingConfig/mode"))
            .and_then(Value::as_str)
            .is_some_and(|mode| mode == "NONE");
        if !none {
            let config = object_entry(obj, "toolConfig");
            let calling = object_entry(config, "functionCallingConfig");
            calling.insert("mode".into(), json!("VALIDATED"));
        }
    }
    limit_output(obj, claude, max_output);
    let session = session_id(obj, project);
    obj.insert("sessionId".into(), json!(session));
    Ok(serde_json::to_vec(
        &json!({"model":model,
        "project":project, "userAgent":"antigravity", "requestType":"agent",
        "requestId":format!("agent-{task_id}"), "request":inner}),
    )?)
}

/// Move `from` to `to` unless the canonical spelling already won.
fn rename(obj: &mut Map<String, Value>, from: &str, to: &str) {
    if let Some(value) = obj.remove(from) {
        obj.entry(to.to_owned()).or_insert(value);
    }
}

fn object_entry<'a>(obj: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let entry = obj.entry(key.to_owned()).or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    entry.as_object_mut().expect("object")
}

/// Proto-JSON accepts both spellings upstream, but every rule below reads the
/// camelCase one, so a snake_case request must not slip past them.
fn canonicalize(obj: &mut Map<String, Value>) {
    for (from, to) in [
        ("system_instruction", "systemInstruction"),
        ("generation_config", "generationConfig"),
        ("tool_config", "toolConfig"),
        ("session_id", "sessionId"),
        ("cached_content", "cachedContent"),
    ] {
        rename(obj, from, to);
    }
    if let Some(config) = obj.get_mut("toolConfig").and_then(Value::as_object_mut) {
        rename(config, "function_calling_config", "functionCallingConfig");
        if let Some(calling) = config
            .get_mut("functionCallingConfig")
            .and_then(Value::as_object_mut)
        {
            rename(calling, "allowed_function_names", "allowedFunctionNames");
            if let Some(mode) = calling.get("mode").and_then(Value::as_str) {
                let mode = mode.trim().to_ascii_uppercase();
                calling.insert("mode".into(), json!(mode));
            }
        }
    }
    if let Some(generation) = obj.get_mut("generationConfig").and_then(Value::as_object_mut) {
        for (from, to) in [
            ("max_output_tokens", "maxOutputTokens"),
            ("thinking_config", "thinkingConfig"),
            ("response_mime_type", "responseMimeType"),
            ("response_schema", "responseSchema"),
            ("response_json_schema", "responseJsonSchema"),
            ("stop_sequences", "stopSequences"),
            ("top_p", "topP"),
            ("top_k", "topK"),
            ("candidate_count", "candidateCount"),
            ("response_modalities", "responseModalities"),
            ("presence_penalty", "presencePenalty"),
            ("frequency_penalty", "frequencyPenalty"),
        ] {
            rename(generation, from, to);
        }
        if let Some(thinking) = generation
            .get_mut("thinkingConfig")
            .and_then(Value::as_object_mut)
        {
            rename(thinking, "thinking_budget", "thinkingBudget");
            rename(thinking, "thinking_level", "thinkingLevel");
            rename(thinking, "include_thoughts", "includeThoughts");
            if let Some(level) = thinking.get("thinkingLevel").and_then(Value::as_str) {
                let level = level.trim();
                // Numeric levels travel as numbers; named ones as the enum's upper case.
                let level = level
                    .parse::<i64>()
                    .map(|n| json!(n))
                    .unwrap_or_else(|_| json!(level.to_ascii_uppercase()));
                thinking.insert("thinkingLevel".into(), level);
            }
        }
    }
    if let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools.iter_mut().filter_map(Value::as_object_mut) {
            rename(tool, "function_declarations", "functionDeclarations");
            rename(tool, "google_search", "googleSearch");
            rename(tool, "code_execution", "codeExecution");
            rename(tool, "url_context", "urlContext");
            if let Some(declarations) = tool
                .get_mut("functionDeclarations")
                .and_then(Value::as_array_mut)
            {
                for declaration in declarations.iter_mut().filter_map(Value::as_object_mut) {
                    rename(declaration, "parameters_json_schema", "parametersJsonSchema");
                    rename(declaration, "response_json_schema", "responseJsonSchema");
                }
            }
        }
    }
}

/// CLIProxyAPI's `antigravity_structured_output.go` model set: these Claude
/// bridges ignore response schemas, so the schema becomes an instruction.
fn prompts_structured_output(lower: &str) -> bool {
    let mut name = lower.strip_prefix("claude-").unwrap_or(lower);
    if let Some(stripped) = name.strip_suffix(']') {
        let Some(open) = stripped.rfind('[') else {
            return false;
        };
        let tag = &stripped[open + 1..];
        if tag.is_empty() || tag.contains(']') {
            return false;
        }
        name = &stripped[..open];
    }
    if let Some(rest) = name.strip_prefix("fable-") {
        return rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && rest
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'));
    }
    let Some(mut rest) = name
        .strip_prefix("opus-5-5")
        .or_else(|| name.strip_prefix("sonnet-5-5"))
    else {
        return false;
    };
    for effort in ["xhigh", "low", "medium", "high", "max", "reasoning"] {
        if let Some(after) = rest.strip_prefix('-').and_then(|r| r.strip_prefix(effort)) {
            if after.is_empty() || after.starts_with('-') {
                rest = after;
                break;
            }
        }
    }
    if let Some(date) = rest.strip_prefix('-') {
        if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) {
            rest = "";
        }
    }
    rest.is_empty()
}

fn rewrite_structured_output(obj: &mut Map<String, Value>) -> bool {
    let Some(generation) = obj.get_mut("generationConfig").and_then(Value::as_object_mut) else {
        return false;
    };
    let Some(schema) = ["responseSchema", "responseJsonSchema"]
        .iter()
        .find_map(|key| generation.get(*key).filter(|v| v.is_object()).cloned())
    else {
        return false;
    };
    for key in ["responseSchema", "responseJsonSchema", "responseMimeType"] {
        generation.remove(key);
    }
    if generation.is_empty() {
        obj.remove("generationConfig");
    }
    let system = obj
        .entry("systemInstruction")
        .or_insert_with(|| json!({"parts":[]}));
    if let Value::String(text) = system {
        *system = json!({"parts":[{"text":text.clone()}]});
    }
    if !system.is_object() {
        *system = json!({"parts":[]});
    }
    let system = system.as_object_mut().expect("object");
    let parts = system.entry("parts").or_insert_with(|| json!([]));
    if let Value::Object(part) = parts {
        *parts = json!([part.clone()]);
    } else if !parts.is_array() {
        *parts = json!([]);
    }
    parts
        .as_array_mut()
        .expect("array")
        .push(json!({"text": format!("{STRUCTURED_PROMPT}{schema}")}));
    if let Some(calling) = obj
        .get_mut("toolConfig")
        .and_then(|c| c.get_mut("functionCallingConfig"))
        .and_then(Value::as_object_mut)
    {
        if matches!(
            calling.get("mode").and_then(Value::as_str),
            Some("ANY" | "VALIDATED")
        ) {
            calling.insert("mode".into(), json!("AUTO"));
            calling.remove("allowedFunctionNames");
        }
    }
    true
}

fn parts_of(value: Option<Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(parts)) => parts,
        Some(Value::Object(part)) => vec![Value::Object(part)],
        Some(Value::String(text)) => vec![json!({ "text": text })],
        _ => Vec::new(),
    }
}

fn canonical_part(part: &mut Value) {
    let Some(fields) = part.as_object_mut() else {
        return;
    };
    for (from, to) in [
        ("inline_data", "inlineData"),
        ("file_data", "fileData"),
        ("function_call", "functionCall"),
        ("function_response", "functionResponse"),
        ("thought_signature", "thoughtSignature"),
        ("executable_code", "executableCode"),
        ("code_execution_result", "codeExecutionResult"),
        ("video_metadata", "videoMetadata"),
    ] {
        rename(fields, from, to);
    }
    for key in ["inlineData", "fileData"] {
        if let Some(data) = fields.get_mut(key).and_then(Value::as_object_mut) {
            rename(data, "mime_type", "mimeType");
            rename(data, "file_uri", "fileUri");
            rename(data, "display_name", "displayName");
        }
    }
    // The bridge reads a function result from `output`; a bare string `result`
    // would otherwise reach the model as an empty response.
    if let Some(response) = fields
        .get_mut("functionResponse")
        .and_then(|v| v.get_mut("response"))
    {
        if let Some(result) = response.get("result").and_then(Value::as_str).map(str::to_owned) {
            let map = response.as_object_mut().expect("object");
            if map.len() == 1 {
                *response = json!({ "output": result });
            } else {
                map.remove("result");
                map.insert("output".into(), json!(result));
            }
        }
    }
}

/// Signatures are bound to the account that minted them. Asale fails over
/// across sellers, so every signature a buyer replays is foreign to us.
fn strip_signatures(part: &mut Value) {
    let Some(fields) = part.as_object_mut() else {
        return;
    };
    fields.remove("thoughtSignature");
    fields.remove("thought_signature");
    for key in ["functionCall", "functionResponse"] {
        if let Some(inner) = fields.get_mut(key).and_then(Value::as_object_mut) {
            inner.remove("thoughtSignature");
            inner.remove("thought_signature");
        }
    }
    if let Some(extra) = fields.get_mut("extra_content").and_then(Value::as_object_mut) {
        if let Some(google) = extra.get_mut("google").and_then(Value::as_object_mut) {
            google.remove("thought_signature");
            google.remove("thoughtSignature");
            if google.is_empty() {
                extra.remove("google");
            }
        }
        if extra.is_empty() {
            fields.remove("extra_content");
        }
    }
}

fn is_text_only(part: &Value) -> bool {
    part.as_object().is_some_and(|fields| {
        fields.get("text").is_some_and(Value::is_string)
            && fields.keys().all(|k| k == "text" || k == "thought")
    })
}

fn is_blank_text(part: &Value) -> bool {
    is_text_only(part) && part["text"].as_str().is_some_and(|t| t.trim().is_empty())
}

fn normalize_system(obj: &mut Map<String, Value>) {
    let Some(system) = obj.remove("systemInstruction") else {
        return;
    };
    let mut parts = match system {
        Value::Object(mut fields) => parts_of(fields.remove("parts")),
        other => parts_of(Some(other)),
    };
    for part in &mut parts {
        canonical_part(part);
        strip_signatures(part);
    }
    if parts.iter().all(is_text_only) {
        let text = parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .filter(|t| !t.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if text.is_empty() {
            return;
        }
        parts = vec![json!({ "text": text })];
    }
    if parts.is_empty() {
        return;
    }
    obj.insert(
        "systemInstruction".into(),
        json!({"role":"user","parts":parts}),
    );
}

fn normalize_contents(obj: &mut Map<String, Value>, claude: bool) {
    let Some(contents) = obj.get_mut("contents").and_then(Value::as_array_mut) else {
        return;
    };
    let mut normalized: Vec<Value> = Vec::with_capacity(contents.len());
    for mut turn in contents.drain(..) {
        let Some(fields) = turn.as_object_mut() else {
            continue;
        };
        let mut parts = parts_of(fields.remove("parts"));
        for part in &mut parts {
            canonical_part(part);
            strip_signatures(part);
        }
        let answers_call = parts.iter().any(|p| p.get("functionResponse").is_some());
        let role = match fields
            .get("role")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("user") => "user",
            Some("model" | "assistant") => "model",
            _ if answers_call => "user",
            _ => match normalized.last().and_then(|t| t["role"].as_str()) {
                Some("user") => "model",
                _ => "user",
            },
        };
        if claude {
            // Claude thinking blocks cannot be replayed without their own
            // signature; empty text blocks are rejected outright.
            parts.retain(|p| p.get("thought").and_then(Value::as_bool) != Some(true) && !is_blank_text(p));
            if parts.is_empty() {
                continue;
            }
            if role == "user" {
                if let Some(previous) = normalized.last_mut().filter(|t| t["role"] == "user") {
                    if let Some(previous) = previous["parts"].as_array_mut() {
                        previous.extend(parts);
                        continue;
                    }
                }
            }
        } else if role == "model" {
            // Gemini demands a signature on a turn's first call; the sentinel
            // tells the validator to accept history it did not sign.
            if let Some(call) = parts.iter_mut().find(|p| p.get("functionCall").is_some()) {
                call["thoughtSignature"] = json!(SKIP_SIGNATURE);
            }
        }
        fields.insert("role".into(), json!(role));
        fields.insert("parts".into(), Value::Array(parts));
        normalized.push(turn);
    }
    *contents = normalized;
}

/// Gemini on Antigravity rejects caller output limits unless the catalog
/// fixes one; Claude keeps the caller's limit (capped by the catalog) and its
/// thinking budget must stay strictly below it.
fn limit_output(obj: &mut Map<String, Value>, claude: bool, cap: Option<i64>) {
    let cap = cap.filter(|c| *c > 0);
    if cap.is_none() && !obj.contains_key("generationConfig") {
        return;
    }
    let generation = object_entry(obj, "generationConfig");
    generation.remove("max_output_tokens");
    let requested = generation
        .get("maxOutputTokens")
        .and_then(Value::as_i64)
        .filter(|n| *n > 0);
    let effective = match (cap, requested) {
        // A catalog limit is authoritative for every model family.
        (Some(cap), requested) => {
            let limit = requested.map_or(cap, |r| r.min(cap));
            generation.insert("maxOutputTokens".into(), json!(limit));
            limit
        }
        (None, _) if !claude => {
            generation.remove("maxOutputTokens");
            return;
        }
        (None, Some(requested)) => requested,
        (None, None) => return,
    };
    if !claude {
        return;
    }
    let over_budget = generation
        .get("thinkingConfig")
        .and_then(|t| t.get("thinkingBudget"))
        .and_then(Value::as_i64)
        .is_some_and(|b| b >= effective);
    if !over_budget {
        return;
    }
    let budget = effective - 1;
    if budget < MIN_CLAUDE_THINKING {
        generation.remove("thinkingConfig");
    } else {
        generation["thinkingConfig"]["thinkingBudget"] = json!(budget);
    }
}

/// FNV-1a 64 printed as a signed decimal, like the reference client. Scoped
/// to the project so one buyer's conversation never shares a session (and
/// its server-side cache) across seller accounts.
fn session_id(obj: &Map<String, Value>, project: &str) -> String {
    let seed = match obj.get("sessionId").and_then(Value::as_str).map(str::trim) {
        Some(incoming) if !incoming.is_empty() => format!("session:{incoming}"),
        _ => obj
            .get("contents")
            .and_then(Value::as_array)
            .and_then(|turns| turns.iter().find(|t| t["role"] == "user"))
            .map(|turn| format!("first:{}", turn["parts"]))
            .unwrap_or_default(),
    };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in project
        .bytes()
        .chain([0])
        .chain(seed.bytes())
        .chain(SESSION_SALT.iter().copied())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash as i64).to_string()
}

#[derive(Clone, Copy)]
struct Schema {
    /// Claude's bridge rejects multi-branch unions in tool input schemas.
    flatten_unions: bool,
    /// Claude and Gemini 3 Pro reject parameterless object tools.
    placeholder: bool,
    /// Response schemas keep `enum` and `additionalProperties: false`.
    response: bool,
}

/// Translate schema nodes only. Keys in conversation arguments and property
/// names (including "default", "type", etc.) must never be treated as keywords.
/// Like CLIProxyAPI, retain unsupported constraints as description hints.
fn tool_schema(value: &Value, root: &Value, mode: Schema, depth: usize) -> anyhow::Result<Value> {
    anyhow::ensure!(
        depth < 48,
        "Antigravity tool schema is recursive or too deeply nested"
    );
    let mut node = value.as_object().cloned().unwrap_or_default();
    if let Some(reference) = node.remove("$ref") {
        let pointer = reference
            .as_str()
            .and_then(|r| r.strip_prefix('#'))
            .ok_or_else(|| anyhow::anyhow!("Antigravity tools require local schema references"))?;
        let target = root.pointer(pointer).ok_or_else(|| {
            anyhow::anyhow!("Antigravity tool schema has an unresolved reference")
        })?;
        let mut resolved = tool_schema(target, root, mode, depth + 1)?
            .as_object()
            .cloned()
            .unwrap_or_default();
        resolved.extend(node);
        node = resolved;
    }
    let mut hints = Vec::new();
    for key in ["allOf", "anyOf", "oneOf"] {
        let Some(branches) = node.remove(key).and_then(|v| v.as_array().cloned()) else {
            continue;
        };
        let nullable = branches.iter().any(|v| v["type"] == "null");
        let mut branches: Vec<Value> = branches
            .into_iter()
            .filter(|v| v["type"] != "null")
            .map(|v| tool_schema(&v, root, mode, depth + 1))
            .collect::<anyhow::Result<_>>()?;
        if nullable {
            node.insert("nullable".into(), json!(true));
        }
        if key != "allOf" && branches.len() > 1 && !mode.flatten_unions {
            node.insert(key.into(), json!(branches));
            continue;
        }
        if key != "allOf" && branches.len() > 1 {
            hints.push(format!("{key}: {}", json!(branches)));
            // Claude's bridge rejects multi-branch tool unions. Prefer an
            // object branch, matching the reference's strongest-shape policy.
            branches.sort_by_key(|v| {
                std::cmp::Reverse(v["properties"].as_object().map_or(0, |p| p.len() + 1))
            });
            branches.truncate(1);
        }
        for branch in branches {
            if let Some(fields) = branch.as_object() {
                for (key, value) in fields {
                    if key == "properties" {
                        let props = node.entry(key.clone()).or_insert_with(|| json!({}));
                        if let (Some(dest), Some(src)) = (props.as_object_mut(), value.as_object())
                        {
                            dest.extend(src.clone());
                        }
                    } else if key == "required" {
                        let required = node.entry(key.clone()).or_insert_with(|| json!([]));
                        if let (Some(dest), Some(src)) = (required.as_array_mut(), value.as_array())
                        {
                            for v in src {
                                if !dest.contains(v) {
                                    dest.push(v.clone());
                                }
                            }
                        }
                    } else {
                        node.entry(key.clone()).or_insert_with(|| value.clone());
                    }
                }
            }
        }
    }
    if let Some(types) = node.get("type").and_then(Value::as_array).cloned() {
        if types.iter().any(|t| t == "null") {
            node.insert("nullable".into(), json!(true));
        }
        node.insert(
            "type".into(),
            types
                .into_iter()
                .find(|t| t != "null")
                .unwrap_or(json!("string")),
        );
    }
    if mode.response {
        response_enum(&mut node, &mut hints);
    }
    // A positive allow-list keeps unsupported protobuf fields off the wire.
    let keys: Vec<String> = node.keys().cloned().collect();
    for key in keys {
        let kept_by_response = mode.response
            && match key.as_str() {
                "enum" => true,
                "additionalProperties" => node[&key] == json!(false),
                _ => false,
            };
        if !kept_by_response && !matches!(
            key.as_str(),
            "type"
                | "properties"
                | "items"
                | "required"
                | "description"
                | "nullable"
                | "anyOf"
                | "oneOf"
        ) {
            let removed = node.remove(&key).unwrap();
            if !matches!(
                key.as_str(),
                "$defs" | "definitions" | "$schema" | "$id" | "title" | "$comment"
            ) {
                hints.push(format!("{key}: {removed}"));
            }
        }
    }
    if let Some(properties) = node.get_mut("properties").and_then(Value::as_object_mut) {
        for schema in properties.values_mut() {
            *schema = tool_schema(schema, root, mode, depth + 1)?;
        }
        node.insert("type".into(), json!("object"));
    }
    if node
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("array"))
    {
        let items = node
            .remove("items")
            .unwrap_or_else(|| json!({"type":"string"}));
        node.insert(
            "items".into(),
            tool_schema(&items, root, mode, depth + 1)?,
        );
    }
    if let Some(required) = node.remove("required").and_then(|v| v.as_array().cloned()) {
        let mut valid: Vec<Value> = Vec::new();
        for v in required {
            let known = v
                .as_str()
                .is_some_and(|k| node.get("properties").and_then(|p| p.get(k)).is_some());
            if known && !valid.contains(&v) {
                valid.push(v);
            }
        }
        if !valid.is_empty() {
            node.insert("required".into(), json!(valid));
        }
    }
    if mode.placeholder
        && !mode.response
        && node
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("object"))
    {
        let props = node.entry("properties").or_insert_with(|| json!({}));
        if props.as_object().is_some_and(|p| p.is_empty()) {
            *props = json!({"reason":{"type":"string","description":"Brief explanation of why you are calling this tool"}});
            node.insert("required".into(), json!(["reason"]));
        }
    }
    if !hints.is_empty() {
        let existing = node
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        node.insert(
            "description".into(),
            json!(format!("{existing}\n{}", hints.join("; ")).trim()),
        );
    }
    Ok(Value::Object(node))
}

/// Response schemas may constrain values with `enum`, but the proto field is
/// a string list: stringify scalars, drop nulls/blanks, and give up (with a
/// hint) on boolean enums, which the bridge rejects.
fn response_enum(node: &mut Map<String, Value>, hints: &mut Vec<String>) {
    let Some(values) = node.remove("enum") else {
        return;
    };
    let Some(values) = values.as_array() else {
        hints.push(format!("enum: {values}"));
        return;
    };
    if node.get("type").and_then(Value::as_str) == Some("boolean")
        || values.iter().any(Value::is_boolean)
    {
        hints.push(format!("enum: {}", json!(values)));
        return;
    }
    let mut kept = Vec::new();
    for value in values {
        let text = match value {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        };
        if text.trim().is_empty() {
            hints.push(format!("enum value omitted: {value}"));
        } else if !kept.contains(&text) {
            kept.push(text);
        }
    }
    if !kept.is_empty() {
        node.insert("enum".into(), json!(kept));
        node.insert("type".into(), json!("string"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_requires_visible_generated_text() {
        let reply = |parts: Value| json!({"candidates": [{"content": {"parts": parts}}]});
        assert!(!has_visible_reply(&reply(json!([{"text": "thinking", "thought": true}]))));
        assert!(!has_visible_reply(&reply(json!([{"text": " "}]))));
        assert!(has_visible_reply(&reply(json!([{"text": "ok"}]))));
    }

    #[test]
    fn onboarding_selects_a_granted_tier_and_requires_a_safe_operation_path() {
        assert_eq!(login_tier(&json!({})), None);
        assert_eq!(
            login_tier(
                &json!({"currentTier":{"id":"active-tier"},"allowedTiers":[{"id":"default-tier","isDefault":true}]})
            ),
            Some("active-tier")
        );
        // Paid beats current; ids are verbatim and must fit the metadata alphabet.
        assert_eq!(
            login_tier(&json!({"paid_tier":{"id":"g1-pro"},"currentTier":{"id":"free-tier"}})),
            Some("g1-pro")
        );
        assert_eq!(login_tier(&json!({"currentTier":{"id":" padded "}})), None);
        assert_eq!(
            login_tier(&json!({"currentTier":{"id":"bad id"},"allowed_tiers":[
                {"id":"not-default","isDefault":"true"},{"id":"chosen","is_default":true}]})),
            Some("chosen")
        );
        // Returning accounts never lack a tier.
        assert_eq!(default_tier(&json!({})), "free-tier");
        assert_eq!(default_tier(&json!({"currentTier":{"id":" standard-tier "}})), "standard-tier");
        assert_eq!(
            default_tier(&json!({"currentTier":{"id":"cur"},"allowedTiers":[{"id":"def","isDefault":true}]})),
            "def"
        );
        let denied = json!({"cloudaicompanionProject":"managed", "ineligibleTiers":[{"reasonCode":"UNSUPPORTED_CLIENT"}]});
        assert!(check_eligibility(&denied, Some("active-tier"))
            .unwrap_err()
            .to_string()
            .starts_with("UNSUPPORTED_CLIENT:"));
        assert!(onboard_poll_url(INFERENCE, "https://other.invalid/operations/abc").is_err());
        assert!(onboard_poll_url(INFERENCE, "operations/../abc").is_err());
    }

    #[test]
    fn login_eligibility_follows_the_reference_rules() {
        let check = |v: Value, tier: Option<&str>| check_eligibility(&v, tier).map_err(|e| e.to_string());
        let other = |extra: Value| {
            let mut tier = json!({"tierId":"other-tier"});
            for (k, v) in extra.as_object().unwrap() {
                tier[k] = v.clone();
            }
            json!({"ineligibleTiers":[tier]})
        };
        assert!(check(json!({}), None).is_ok());
        assert!(check(json!({"projectValidationError":null}), None).is_ok());
        assert!(check(json!({"project_validation_error":{"code":1}}), Some("t")).is_err());
        // A present null list is malformed, an empty one is fine.
        assert!(check(json!({"ineligible_tiers":null}), Some("t")).unwrap_err().contains("malformed ineligible tier list"));
        assert!(check(json!({"ineligibleTiers":[]}), None).is_ok());
        // Understood denial of another tier is ignored.
        assert!(check(other(json!({"reasonCode":"RESTRICTED_AGE"})), Some("free-tier")).is_ok());
        // ...even an unsupported client, when it names a different tier.
        assert!(check(other(json!({"reason_code":"UNSUPPORTED_CLIENT"})), Some("free-tier")).is_ok());
        // Same tier (case-insensitively), no tier id, or no selected tier rejects.
        assert!(check(other(json!({"reasonCode":"RESTRICTED_AGE"})), Some("OTHER-TIER")).unwrap_err().starts_with("RESTRICTED_AGE:"));
        assert!(check(json!({"ineligibleTiers":[{"reasonCode":"DASHER_USER"}]}), Some("t")).is_err());
        assert!(check(other(json!({"reasonCode":"DASHER_USER"})), None).is_err());
        // Unknown, inconsistent or missing reasons fail closed.
        assert!(check(other(json!({"reasonCode":"SOMETHING_NEW"})), Some("t")).unwrap_err().contains("unrecognized"));
        assert!(check(other(json!({"reasonCode":"DASHER_USER","reason_code":"RESTRICTED_AGE"})), Some("t")).is_err());
        assert!(check(other(json!({"reasonCode":null})), Some("t")).is_err());
        assert!(check(other(json!({})), Some("t")).unwrap_err().contains("without a reason code"));
        // Tier ids must be well-formed and agree across spellings.
        assert!(check(other(json!({"tier_id":"else","reasonCode":"DASHER_USER"})), Some("t")).unwrap_err().contains("malformed ineligible tier ID"));
        assert!(check(json!({"ineligibleTiers":[{"tierId":"bad id","reasonCode":"DASHER_USER"}]}), Some("t")).is_err());
        assert!(check(json!({"ineligibleTiers":[{"tierId":7,"reasonCode":"DASHER_USER"}]}), Some("t")).is_err());
    }

    #[test]
    fn login_project_ids_must_be_bare_gcp_ids() {
        for ok in ["managed", "abc-123", "a2345678901234567890123456789z"] {
            assert!(valid_login_project_id(ok), "{ok}");
        }
        for bad in ["short", "Managed", "1abc-def", "abcde-", "projects/abc", "abc_def1",
            "a23456789012345678901234567890z", "default-cli-project", "agy-sobi-project", ""] {
            assert!(!valid_login_project_id(bad), "{bad}");
        }
    }

    #[test]
    fn version_follows_manifest_with_a_floor() {
        assert_eq!(resolve("2.30.0").0, DEFAULT_VERSION);
        assert_eq!(manifest_version("version: 2.40.1\nfiles: []\n").as_deref(), Some("2.40.1"));
        assert!(user_agent().contains("cl="));
        assert!(user_agent().starts_with("antigravity/hub/"));
    }

    #[test]
    fn missing_project_diagnostic_distinguishes_absence_from_unusable_fields() {
        for (response, expected) in [
            (json!({"other": "private account metadata"}), "missing"),
            (json!({"cloudaicompanionProject": {}}), "empty"),
            (
                json!({"cloudaicompanionProject": {"id": "projects/agy-sobi-project"}}),
                "unusable-id",
            ),
            (
                json!({"cloudaicompanionProject": {"name": "private project metadata"}}),
                "unrecognized-field-format",
            ),
        ] {
            assert_eq!(project(&response), None);
            assert_eq!(missing_project_shape(&response), expected);
        }
    }

    #[test]
    fn onboarding_uses_only_https_google_api_origins() {
        assert_eq!(
            onboarding_base(
                &json!({"endpoint_url": " HTTPS://Regional-Cloudcode-PA.GoogleAPIs.com:443/ "})
            )
            .as_deref(),
            Some("https://regional-cloudcode-pa.googleapis.com/v1internal")
        );
        for endpoint in [
            "http://regional-cloudcode-pa.googleapis.com",
            "https://example.invalid",
            "https://example.invalid@cloudcode-pa.googleapis.com",
            "https://cloudcode-pa.googleapis.com.example.invalid",
            "https://cloudcode-pa.googleapis.com:8443",
            "https://cloudcode-pa.googleapis.com/other",
            "https://cloudcode-pa.googleapis.com/?",
            "https://cloudcode-pa.googleapis.com/#",
            "https://foo..googleapis.com",
            "https://foo.googleapis.com\n",
        ] {
            assert!(
                onboarding_base(&json!({"endpointUrl": endpoint})).is_none(),
                "{endpoint:?}"
            );
        }
    }

    #[test]
    fn claude_tool_schemas_are_normalized_without_changing_history() {
        let history = json!([{"role":"model","parts":[{"functionCall":{"name":"run","args":{"default":42,"type":"literal","additionalProperties":false}}}]}]);
        let body = json!({"contents":history,"tools":[{"functionDeclarations":[{"name":"run","parametersJsonSchema":{
            "$defs":{"Arg":{"type":["string","null"],"enum":["a","b"]}},
            "type":"object","properties":{"default":{"$ref":"#/$defs/Arg"},"items":{"type":"array"}},
            "additionalProperties":false,"required":["default","missing"]
        }},{"name":"status"}]}]});
        let output: Value = serde_json::from_slice(
            &request(
                &serde_json::to_vec(&body).unwrap(),
                "claude-sonnet-4-5",
                "p",
                "t",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(output["request"]["contents"], history);
        assert_eq!(
            output["request"]["toolConfig"]["functionCallingConfig"]["mode"],
            "VALIDATED"
        );
        let schema = &output["request"]["tools"][0]["functionDeclarations"][0]["parameters"];
        assert!(schema.get("additionalProperties").is_none());
        assert_eq!(schema["properties"]["default"]["type"], "string");
        assert_eq!(schema["properties"]["default"]["nullable"], true);
        assert!(schema["properties"]["default"]["description"]
            .as_str()
            .unwrap()
            .contains("enum"));
        assert_eq!(schema["properties"]["items"]["items"]["type"], "string");
        assert_eq!(schema["required"], json!(["default"]));
        assert_eq!(
            output["request"]["tools"][0]["functionDeclarations"][1]["parameters"]["required"],
            json!(["reason"])
        );
        let cyclic = json!({"$ref":"#"});
        let mode = Schema { flatten_unions: true, placeholder: true, response: false };
        assert!(tool_schema(&cyclic, &cyclic, mode, 0).is_err());
    }

    #[test]
    fn envelope_scrubs_foreign_signatures_and_keeps_session_stable() {
        let input = br#"{"model":"ignored","stream":true,"contents":[{"role":"user","parts":[{"text":"hi"}]},{"role":"model","parts":[{"functionCall":{"name":"read","args":{}},"thoughtSignature":"upstream-signature"}]}],"tools":[{"functionDeclarations":[{"name":"read"}]}]}"#;
        let value: Value =
            serde_json::from_slice(&request(input, "models/claude-sonnet-4-5", "p", "t").unwrap())
                .unwrap();
        assert_eq!(value["userAgent"], "antigravity");
        assert_eq!(value["requestType"], "agent");
        assert_eq!(value["model"], "claude-sonnet-4-5");
        let call = &value["request"]["contents"][1]["parts"][0];
        assert!(call.get("thoughtSignature").is_none(), "{call}");
        assert!(value["request"].get("stream").is_none());
        assert_eq!(
            value["request"]["tools"][0]["functionDeclarations"][0]["name"],
            "read"
        );
        let retry: Value =
            serde_json::from_slice(&request(input, "claude-sonnet-4-5", "p", "retry").unwrap())
                .unwrap();
        assert_eq!(value["request"]["sessionId"], retry["request"]["sessionId"]);
        let session = value["request"]["sessionId"].as_str().unwrap();
        assert!(session.parse::<i64>().is_ok());
        let other: Value =
            serde_json::from_slice(&request(input, "claude-sonnet-4-5", "q", "t").unwrap())
                .unwrap();
        assert_ne!(value["request"]["sessionId"], other["request"]["sessionId"]);

        let gemini: Value =
            serde_json::from_slice(&request(input, "gemini-3.5-flash", "p", "t").unwrap()).unwrap();
        assert_eq!(
            gemini["request"]["contents"][1]["parts"][0]["thoughtSignature"],
            SKIP_SIGNATURE
        );
        assert!(gemini["request"].get("toolConfig").is_none());
    }

    fn build(body: Value, model: &str, cap: Option<i64>) -> Value {
        let bytes = request_capped(&serde_json::to_vec(&body).unwrap(), model, "p", "t", cap).unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["request"].clone()
    }

    #[test]
    fn claude_names_follow_the_reference_detector() {
        for model in ["claude-sonnet-4-5", "anthropic/x", "vendor/anthropic/x", "fable-1", "x/opus-5-5", "Haiku-4(thinking)"] {
            assert!(is_claude(model), "{model}");
        }
        for model in ["gemini-3-pro", "gpt-oss-120b", "opus", "x/sonnet"] {
            assert!(!is_claude(model), "{model}");
        }
    }

    #[test]
    fn claude_history_drops_thoughts_and_merges_user_turns() {
        let body = json!({
            "system_instruction": {"parts": [{"text":"a"},{"text":" "},{"text":"b","thought_signature":"x"}]},
            "contents": [
                {"role":"user","parts":[{"text":"q"}]},
                {"role":"model","parts":[{"text":"plan","thought":true,"thoughtSignature":"s"},{"text":""}]},
                {"role":"user","parts":[{"function_response":{"name":"f","response":{"result":"done"}}}]},
                {"role":"assistant","parts":[{"text":"ok","extra_content":{"google":{"thought_signature":"z"}}}]}
            ]
        });
        let req = build(body, "claude-opus-4-6", None);
        assert_eq!(req["systemInstruction"], json!({"role":"user","parts":[{"text":"a\n\nb"}]}));
        let contents = req["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 2, "{contents:?}");
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[0]["parts"][1]["functionResponse"]["response"], json!({"output":"done"}));
        assert_eq!(contents[1], json!({"role":"model","parts":[{"text":"ok"}]}));
        assert_eq!(req["toolConfig"]["functionCallingConfig"]["mode"], "VALIDATED");
    }

    #[test]
    fn function_result_keeps_sibling_fields() {
        let body = json!({"contents":[{"role":"user","parts":[{"functionResponse":{"name":"f","response":{"result":"r","id":1}}}]}]});
        let req = build(body, "gemini-3.5-flash", None);
        assert_eq!(req["contents"][0]["parts"][0]["functionResponse"]["response"], json!({"output":"r","id":1}));
    }

    #[test]
    fn validated_mode_respects_none_and_keeps_allow_list() {
        let none = build(json!({"contents":[],"tool_config":{"function_calling_config":{"mode":"none"}}}), "claude-sonnet-4-5", None);
        assert_eq!(none["toolConfig"]["functionCallingConfig"]["mode"], "NONE");
        let any = build(json!({"contents":[],"toolConfig":{"functionCallingConfig":{"mode":"ANY","allowedFunctionNames":["f"]}}}), "claude-sonnet-4-5", None);
        assert_eq!(any["toolConfig"]["functionCallingConfig"], json!({"mode":"VALIDATED","allowedFunctionNames":["f"]}));
    }

    #[test]
    fn structured_output_becomes_an_instruction_for_bridged_claude() {
        for model in ["claude-opus-5-5", "sonnet-5-5-high-20260101", "opus-5-5[1m]", "fable-2.1", "claude-fable-x"] {
            assert!(prompts_structured_output(model), "{model}");
        }
        for model in ["claude-opus-5-6", "opus-5-5-turbo", "fable-", "opus-5-5[]", "claude-sonnet-4-5"] {
            assert!(!prompts_structured_output(model), "{model}");
        }
        let body = json!({
            "contents":[{"role":"user","parts":[{"text":"q"}]}],
            "systemInstruction":"base",
            "generation_config":{"response_mime_type":"application/json","response_json_schema":{"type":"object","properties":{"a":{"type":"string"}}}},
            "toolConfig":{"functionCallingConfig":{"mode":"ANY","allowedFunctionNames":["f"]}}
        });
        let req = build(body, "claude-opus-5-5", None);
        assert!(req.get("generationConfig").is_none(), "{req}");
        let text = req["systemInstruction"]["parts"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("base\n\nYou must format"), "{text}");
        assert!(text.contains(r#""properties""#));
        assert_eq!(req["toolConfig"]["functionCallingConfig"], json!({"mode":"AUTO"}));
    }

    #[test]
    fn response_schemas_keep_enums_without_renaming() {
        let body = json!({"contents":[],"generationConfig":{"responseJsonSchema":{
            "type":"object","additionalProperties":false,
            "properties":{"kind":{"type":"string","enum":["a",null,"",3]},"flag":{"type":"boolean","enum":[true]}},
            "required":["kind","kind"]
        }}});
        let req = build(body, "gemini-3.5-flash", None);
        let schema = &req["generationConfig"]["responseJsonSchema"];
        assert!(req["generationConfig"].get("responseSchema").is_none());
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"]["kind"]["enum"], json!(["a","3"]));
        assert!(schema["properties"]["flag"].get("enum").is_none());
        assert_eq!(schema["required"], json!(["kind"]));
    }

    #[test]
    fn placeholder_applies_to_gemini_pro_but_not_flash() {
        let body = json!({"contents":[],"tools":[{"function_declarations":[{"name":"s","parameters_json_schema":{"type":"object"}}]}]});
        let pro = build(body.clone(), "gemini-3.1-pro-high", None);
        assert_eq!(pro["tools"][0]["functionDeclarations"][0]["parameters"]["required"], json!(["reason"]));
        let flash = build(body, "gemini-3.5-flash", None);
        assert!(flash["tools"][0]["functionDeclarations"][0]["parameters"].get("required").is_none());
    }

    #[test]
    fn thinking_levels_are_normalized() {
        let req = build(json!({"contents":[],"generationConfig":{"thinking_config":{"thinking_level":"xhigh"}}}), "gemini-3.5-flash", None);
        assert_eq!(req["generationConfig"]["thinkingConfig"]["thinkingLevel"], "XHIGH");
        let req = build(json!({"contents":[],"generationConfig":{"thinkingConfig":{"thinkingLevel":"5"}}}), "gemini-3.5-flash", None);
        assert_eq!(req["generationConfig"]["thinkingConfig"]["thinkingLevel"], 5);
    }

    #[test]
    fn output_limits_follow_model_family_and_catalog() {
        let gemini = build(json!({"contents":[],"generationConfig":{"maxOutputTokens":9000}}), "gemini-3.5-flash", None);
        assert!(gemini["generationConfig"].get("maxOutputTokens").is_none());
        let capped = build(json!({"contents":[],"generationConfig":{"maxOutputTokens":90000}}), "gemini-3.5-flash", Some(65535));
        assert_eq!(capped["generationConfig"]["maxOutputTokens"], 65535);
        let defaulted = build(json!({"contents":[]}), "gemini-3.5-flash", Some(1000));
        assert_eq!(defaulted["generationConfig"]["maxOutputTokens"], 1000);

        let claude = build(json!({"contents":[],"generationConfig":{"maxOutputTokens":8000,"thinkingConfig":{"thinkingBudget":8000}}}), "claude-sonnet-4-5", None);
        assert_eq!(claude["generationConfig"]["maxOutputTokens"], 8000);
        assert_eq!(claude["generationConfig"]["thinkingConfig"]["thinkingBudget"], 7999);
        let tiny = build(json!({"contents":[],"generationConfig":{"maxOutputTokens":900,"thinkingConfig":{"thinkingBudget":2000}}}), "claude-sonnet-4-5", None);
        assert!(tiny["generationConfig"].get("thinkingConfig").is_none());
        let kept = build(json!({"contents":[],"generationConfig":{"maxOutputTokens":64000,"thinkingConfig":{"thinkingBudget":4000}}}), "claude-sonnet-4-5", Some(32000));
        assert_eq!(kept["generationConfig"]["maxOutputTokens"], 32000);
        assert_eq!(kept["generationConfig"]["thinkingConfig"]["thinkingBudget"], 4000);
    }

    #[test]
    fn model_discovery_distinguishes_empty_from_malformed() {
        assert_eq!(
            models(&json!({"models":{
                "gemini-3.5-flash":{"authorized":true}, "claude-sonnet-4-5":{},
                "disabled":{"disabled":true}, "internal":{"visibility":"INTERNAL"},
                "not-granted":{"authorized":false}
            }}))
            .unwrap(),
            vec!["claude-sonnet-4-5", "gemini-3.5-flash"]
        );
        assert!(models(&json!({"models":{}})).unwrap().is_empty());
        assert!(models(&json!({})).is_err());
    }

    #[test]
    fn catalog_ids_are_case_folded_and_restricted_like_go() {
        let mut map = json!({
            " Gemini-3.5-Flash ":{}, "models/claude-opus-4-6":{}, "has space":{}, "a/b":{},
            "gemini-pro-orchestrator":{}, "gemini-flash-worker-agy":{}, "scalar":"not an object"
        });
        map[&"x".repeat(257)] = json!({});
        let account = catalog(&json!({"models": map})).unwrap();
        assert_eq!(account.models, vec!["claude-opus-4-6", "gemini-3.5-flash"]);
    }

    #[test]
    fn an_unavailable_spelling_withholds_every_spelling() {
        let account = catalog(&json!({"models":{
            "gemini-3-pro":{}, "GEMINI-3-PRO":{"disabled":true},
            "gemini-3-flash":{"visibility":"authorized"}, "dup":{}, "DUP":"scalar"
        }})).unwrap();
        assert_eq!(account.models, vec!["dup", "gemini-3-flash"]);
    }

    #[test]
    fn malformed_catalog_fields_reject_the_whole_catalog() {
        let many: Map<String, Value> = (0..1025).map(|i| (format!("m{i}"), json!({}))).collect();
        assert!(catalog(&json!({"models": many})).is_err());
        assert!(catalog(&json!({"models":{}, "webSearchModelIds":"x"})).is_err());
        assert!(catalog(&json!({"models":{}, "webSearchModelIds":[1]})).is_err());
        assert!(catalog(&json!({"models":{}, "deprecatedModelIds":[]})).is_err());
        assert!(catalog(&json!({"models":{}, "webSearchModelIds":null, "deprecatedModelIds":null})).is_ok());
    }

    #[test]
    fn retired_ids_reroute_to_a_served_model() {
        let account = catalog(&json!({
            "models":{"gemini-3.1-pro":{}, "gemini-3-flash":{}, "blocked-old":{"disabled":true}},
            "deprecatedModelIds":{
                "Gemini-3-Pro-Preview":{"newModelId":"gemini-3-pro"},
                "gemini-3-pro":{"newModelId":"gemini-3.1-pro"},
                "gemini-3-flash":{"newModelId":"gemini-3.1-pro"},
                "gone":{"newModelId":"not-served"},
                "loop-a":{"newModelId":"loop-b"}, "loop-b":{"newModelId":"loop-a"},
                "self":{"newModelId":"SELF"},
                "blocked-old":{"newModelId":"gemini-3.1-pro"},
                "snake":{"new_model_id":"gemini-3.1-pro"},
                "junk":"x"
            }
        })).unwrap();
        assert_eq!(account.models, vec!["gemini-3-flash", "gemini-3.1-pro"]);
        assert_eq!(account.deprecated, std::collections::BTreeMap::from([
            ("gemini-3-pro".to_owned(), "gemini-3.1-pro".to_owned()),
            ("gemini-3-pro-preview".to_owned(), "gemini-3.1-pro".to_owned()),
            ("snake".to_owned(), "gemini-3.1-pro".to_owned()),
        ]));
        assert_eq!(account.upstream_id("gemini-3-pro-preview"), "gemini-3.1-pro");
        assert_eq!(account.upstream_id("gemini-3-flash"), "gemini-3-flash");
        assert_eq!(account.served_ids().len(), 5);
        let snake = catalog(&json!({"models":{"b":{}}, "deprecated_model_ids":{"a":{"newModelId":"b"}}})).unwrap();
        assert_eq!(snake.upstream_id("a"), "b");
    }

    #[test]
    fn listings_without_reroutes_round_trip_unchanged() {
        let old: Account = serde_json::from_str(r#"{"project":"p","models":["m"]}"#).unwrap();
        assert!(old.deprecated.is_empty());
        assert_eq!(serde_json::to_string(&old).unwrap(), r#"{"project":"p","models":["m"]}"#);
    }

    #[tokio::test]
    async fn discovery_uses_the_managed_project_to_fetch_account_models() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (onboarding, empty_operation, reloaded_project) in [
            (false, false, None),
            (true, false, None),
            (true, true, Some("projects/managed")),
            (true, true, None),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}/v1internal", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let mut steps = vec![(
                    "loadCodeAssist",
                    if onboarding {
                        json!({"currentTier":{"id":"paid-tier"},"ineligibleTiers":[{"tierId":"other-tier","reasonCode":"INELIGIBLE_ACCOUNT","reasonMessage":"not on the other plan"}]})
                    } else {
                        json!({"cloudaicompanionProject":{"id":"managed"}})
                    },
                )];
                if !onboarding {
                    // A login without a paid tier re-checks eligibility bound to the project.
                    steps.push((
                        "loadCodeAssist",
                        json!({"cloudaicompanionProject":"managed","currentTier":{"id":"paid-tier"}}),
                    ));
                }
                if onboarding {
                    steps.push(("onboardUser", json!({"name":"operations/activate"})));
                    let completed = if empty_operation {
                        json!({"done":true,"response":{}})
                    } else {
                        json!({"done":true,"response":{"cloudaicompanionProject":{"id":"managed"}}})
                    };
                    steps.push(("poll", completed));
                    if empty_operation {
                        let reloaded = match reloaded_project {
                            Some(id) => json!({"cloudaicompanionProject":{"id":id}}),
                            None => json!({"cloudaicompanionProject":"agy-sobi-project"}),
                        };
                        steps.push(("loadCodeAssist", reloaded));
                    }
                }
                if !empty_operation || reloaded_project.is_some() {
                    steps.push((
                        "fetchAvailableModels",
                        json!({"models":{"gemini-3.5-flash":{},"claude-sonnet-4-5":{}}}),
                    ));
                }
                for (method, body) in steps {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut input = Vec::new();
                    loop {
                        let mut buf = [0; 4096];
                        let n = socket.read(&mut buf).await.unwrap();
                        assert!(n > 0);
                        input.extend_from_slice(&buf[..n]);
                        let raw = String::from_utf8_lossy(&input);
                        if let Some((headers, data)) = raw.split_once("\r\n\r\n") {
                            let length = headers
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|v| v.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            if data.len() >= length {
                                break;
                            }
                        }
                    }
                    let raw = String::from_utf8(input).unwrap();
                    if method == "poll" {
                        assert!(raw.starts_with("GET /v1internal/operations/activate "));
                    } else {
                        assert!(raw.starts_with(&format!("POST /v1internal:{method} ")));
                    }
                    if method == "loadCodeAssist" {
                        assert!(raw.contains("FULL_ELIGIBILITY_CHECK"));
                    }
                    assert!(raw
                        .to_ascii_lowercase()
                        .contains("authorization: bearer test"));
                    if method == "onboardUser" {
                        assert!(raw.contains(r#""tierId":"paid-tier""#));
                        assert!(raw.contains(r#""ideType":"ANTIGRAVITY""#));
                    }
                    if method == "fetchAvailableModels" {
                        assert!(raw.contains(r#""project":"managed""#));
                    }
                    let data = body.to_string();
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len()).as_bytes()).await.unwrap();
                }
            });
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            let result = tokio::time::timeout(
                Duration::from_secs(8),
                discover_at(&http, &base, &base, "test", true),
            )
            .await
            .unwrap();
            if empty_operation && reloaded_project.is_none() {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("no Antigravity project after onboarding"));
                assert!(error.contains("eligibility: missing"));
                assert!(error.contains("recheck: unusable-id"));
                assert!(!error.contains("agy-sobi-project"));
            } else {
                let account = result.unwrap();
                assert_eq!(account.project, "managed");
                assert_eq!(
                    account.models,
                    vec!["claude-sonnet-4-5", "gemini-3.5-flash"]
                );
            }
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn rejected_accounts_are_not_onboarded() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1internal", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains(":loadCodeAssist"));
            assert!(req.contains("ANTIGRAVITY"));
            let body = r#"{"ineligibleTiers":[{"reasonCode":"UNSUPPORTED_CLIENT","reasonMessage":"migrate"}]}"#;
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let error = resolve_project_at(
            &reqwest::Client::builder().no_proxy().build().unwrap(),
            &base,
            &base,
            "test",
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "UNSUPPORTED_CLIENT: migrate");
        server.await.unwrap();
    }
}

#[cfg(test)]
mod oauth_tests {
    use super::*;
    use crate::antigravity_error::TerminalGrant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// One-shot HTTP server: returns the URL and a handle yielding the raw request.
    async fn one_shot(status: u16, body: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).await.unwrap();
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let len = text[..end]
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                        .unwrap_or(0);
                    if raw.len() >= end + 4 + len || n == 0 {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&raw).to_string()
        });
        (url, handle)
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    #[tokio::test]
    async fn refresh_sends_go_form_and_caps_expiry() {
        let (url, req) = one_shot(200, r#"{"access_token":"  ya29.new  ","expires_in":999999,"refresh_token":" 1//rotated "}"#).await;
        let before = now_secs();
        let t = refresh_token_at(&client(), &url, "cid", "csec", "1//old").await.unwrap();
        let req = req.await.unwrap();
        assert!(req.starts_with("POST /token HTTP/1.1"));
        assert!(req.to_ascii_lowercase().contains("user-agent: go-http-client/1.1"));
        assert!(req.contains("client_id=cid&client_secret=csec&grant_type=refresh_token&refresh_token=1%2F%2Fold"));
        assert_eq!(t.access_token, "ya29.new");
        assert_eq!(t.refresh_token.as_deref(), Some("1//rotated"));
        let exp = t.expires_at.unwrap();
        assert!(exp >= before + 86_400 && exp <= now_secs() + 86_400);
    }

    #[tokio::test]
    async fn refresh_keeps_old_token_when_not_rotated() {
        let (url, _req) = one_shot(200, r#"{"access_token":"a","expires_in":3599}"#).await;
        let t = refresh_token_at(&client(), &url, "c", "s", "1//old").await.unwrap();
        assert_eq!(t.refresh_token.as_deref(), Some("1//old"));
    }

    #[tokio::test]
    async fn refresh_rejects_bad_success_bodies() {
        for (body, want) in [
            (r#"{"access_token":"  ","expires_in":3600}"#, "empty access_token"),
            (r#"{"access_token":"a","expires_in":0}"#, "non-positive expires_in"),
            (r#"{"access_token":"a"}"#, "non-positive expires_in"),
            (r#"{"error":{"code":403,"status":"PERMISSION_DENIED","message":"denied"}}"#, "in-band error"),
            ("not json", "invalid token response"),
        ] {
            let (url, _req) = one_shot(200, body).await;
            let e = refresh_token_at(&client(), &url, "c", "s", "r").await.unwrap_err();
            assert!(e.to_string().contains(want), "{body}: {e}");
        }
    }

    #[tokio::test]
    async fn refresh_terminal_grant_is_typed() {
        let (url, _req) = one_shot(400, r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#).await;
        let e = refresh_token_at(&client(), &url, "c", "s", "r").await.unwrap_err();
        let tg = e.downcast_ref::<TerminalGrant>().expect("terminal grant");
        assert_eq!(tg.code, "invalid_grant");
        assert_eq!(tg.detail, "invalid_grant: Token has been expired or revoked.");
    }

    #[tokio::test]
    async fn refresh_transient_errors_are_not_terminal() {
        let (url, _req) = one_shot(500, "").await;
        let e = refresh_token_at(&client(), &url, "c", "s", "r").await.unwrap_err();
        assert!(e.downcast_ref::<TerminalGrant>().is_none());
        assert!(e.to_string().contains("antigravity token refresh failed with status 500"), "{e}");
        let (url, _req) = one_shot(400, r#"{"error":"invalid_grant","error_description":"Bad Request"}"#).await;
        let e = refresh_token_at(&client(), &url, "c", "s", "r").await.unwrap_err();
        assert!(e.downcast_ref::<TerminalGrant>().is_none());
        assert!(e.to_string().contains("invalid_grant: Bad Request"), "{e}");
    }

    #[tokio::test]
    async fn exchange_matches_go() {
        let (url, req) = one_shot(200, r#"{"access_token":"a","refresh_token":"r"}"#).await;
        let v = exchange_code(&client(), &url, "cid", "sec", "the-code", "http://localhost:51121/oauth-callback", "  ver  ")
            .await
            .unwrap();
        assert_eq!(v["access_token"], "a");
        let req = req.await.unwrap();
        assert!(req.contains("grant_type=authorization_code"));
        assert!(req.ends_with("&code_verifier=ver"), "{req}");

        let (url, req) = one_shot(200, r#"{}"#).await;
        exchange_code(&client(), &url, "c", "s", "x", "r", "   ").await.unwrap();
        assert!(!req.await.unwrap().contains("code_verifier"));

        let (url, _req) = one_shot(400, r#"{"error":"invalid_grant","error_description":"Malformed auth code."}"#).await;
        let e = exchange_code(&client(), &url, "c", "s", "x", "r", "").await.unwrap_err();
        assert_eq!(e.to_string(), "antigravity token exchange: request failed: status 400: invalid_grant: Malformed auth code.");

        let (url, _req) = one_shot(502, "").await;
        let e = exchange_code(&client(), &url, "c", "s", "x", "r", "").await.unwrap_err();
        assert_eq!(e.to_string(), "antigravity token exchange: request failed: status 502");

        let (url, _req) = one_shot(200, "<html>").await;
        let e = exchange_code(&client(), &url, "c", "s", "x", "r", "").await.unwrap_err();
        assert_eq!(e.to_string(), "antigravity token exchange: invalid token response");
    }

    #[tokio::test]
    async fn userinfo_login_identity_over_http() {
        let (url, req) = one_shot(200, r#"{"email":" A@Example.com ","verified_email":true,"id":"1234567890"}"#).await;
        let (email, id) = fetch_login_identity(&client(), &url, " ya29.tok ").await.unwrap();
        assert_eq!((email.as_str(), id.as_str()), ("A@Example.com", "1234567890"));
        let req = req.await.unwrap().to_ascii_lowercase();
        assert!(req.starts_with("get /token"));
        assert!(req.contains("authorization: bearer ya29.tok"));
        assert!(req.contains(&format!("user-agent: {}", user_agent().to_ascii_lowercase())));

        let (url, _req) = one_shot(401, r#"{"error":"secret ya29.zzz"}"#).await;
        let e = fetch_login_identity(&client(), &url, "t").await.unwrap_err();
        assert_eq!(e.to_string(), "antigravity userinfo: request failed: status 401");

        assert!(fetch_login_identity(&client(), "http://127.0.0.1:9/", "  ").await.is_err());
    }

    #[test]
    fn login_identity_rules() {
        let ok = serde_json::json!({"email":"u@x.io","verified_email":true,"id":"42"});
        assert_eq!(login_identity(&ok).unwrap(), ("u@x.io".to_string(), "42".to_string()));
        for (v, want) in [
            (serde_json::json!({"email":"u@x.io","verified_email":false,"id":"42"}), "verified account identity"),
            (serde_json::json!({"email":"u@x.io","verified_email":"true","id":"42"}), "verified account identity"),
            (serde_json::json!({"email":"u@x.io","verified_email":true}), "verified account identity"),
            (serde_json::json!({"email":"u@x.io","verified_email":true,"id":"4a2"}), "verified account identity"),
            (serde_json::json!({"email":"u@x.io","verified_email":true,"id":42}), "verified account identity"),
            (serde_json::json!({"email":"u@x.io","verified_email":true,"id":"1".repeat(129)}), "verified account identity"),
            // 邮箱先于身份校验
            (serde_json::json!({"email":"bad","verified_email":false}), "missing or invalid email"),
            (serde_json::json!({"verified_email":true,"id":"1"}), "missing or invalid email"),
        ] {
            let e = login_identity(&v).unwrap_err().to_string();
            assert!(e.contains(want), "{v}: {e}");
        }
        assert!(login_identity(&serde_json::json!({"email":"u@x.io","verified_email":true,"id":"1".repeat(128)})).is_ok());
    }

    #[test]
    fn email_normalization() {
        assert_eq!(normalize_email("  a.b+c@gmail.com "), "a.b+c@gmail.com");
        for bad in [
            "", "plain", "a@b@c", "a..b@x.io", ".a@x.io", "a.@x.io", "a@.x.io", "a@x.io.", "@x.io", "a@",
            "a/b@x.io", "a\\b@x.io", "a:b@x.io", "a*b@x.io", "a?b@x.io", "a\"b@x.io", "a<b@x.io", "a|b@x.io",
            "a b@x.io", "\u{e9}@x.io", "a@x.io\n", "a\t@x.io",
        ] {
            assert_eq!(normalize_email(bad), "", "{bad:?}");
        }
        let long = format!("{}@x.io", "a".repeat(236));
        assert_eq!(normalize_email(&long), "");
        let edge = format!("{}@x.io", "a".repeat(235));
        assert_eq!(normalize_email(&edge), edge);
    }
}

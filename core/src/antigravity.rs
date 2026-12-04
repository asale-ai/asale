//! Antigravity's OAuth control plane and inference envelope.
//! Protocol reference: CLIProxyAPI's Antigravity authenticator and executor.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

pub const INFERENCE: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal";
const DEFAULT_VERSION: &str = "2.37.0";

pub fn user_agent() -> String {
    let version = std::env::var("ASALE_ANTIGRAVITY_VERSION")
        .ok()
        .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
        .unwrap_or_else(|| {
            option_env!("ASALE_ANTIGRAVITY_VERSION")
                .unwrap_or(DEFAULT_VERSION)
                .into()
        });
    let build = if version == DEFAULT_VERSION {
        "; cl=1033035865"
    } else {
        ""
    };
    format!("antigravity/hub/{version} (aidev_client; os_type=darwin; arch=arm64{build})")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub project: String,
    pub models: Vec<String>,
}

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
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.trim().parse::<i64>().ok());
    let bytes = resp.bytes().await?;
    if !status.is_success() {
        let detail = String::from_utf8_lossy(&bytes).into_owned();
        return Err(ApiError {
            status: status.as_u16(),
            reset_at: matches!(status.as_u16(), 429 | 503)
                .then(|| throttling(&detail).reset_at(retry_after, unix_now()))
                .flatten(),
            detail,
        }
        .into());
    }
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|error| anyhow::anyhow!("Antigravity {method} returned invalid JSON: {error}"))?;
    anyhow::ensure!(
        value.get("error").is_none(),
        "Antigravity {method} returned an error: {value}"
    );
    Ok(value)
}

#[derive(Default)]
pub(crate) struct Throttling {
    pub model_capacity: bool,
    pub quota_exhausted: bool,
    retry_seconds: Option<i64>,
}

impl Throttling {
    pub fn reset_at(&self, retry_after: Option<i64>, now: i64) -> Option<i64> {
        retry_after
            .into_iter()
            .chain(self.retry_seconds)
            .filter(|seconds| *seconds > 0)
            .max()
            .map(|seconds| now.saturating_add(seconds))
    }
}

pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64)
}

pub(crate) fn throttling(body: &str) -> Throttling {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return Throttling::default();
    };
    let root = match value.as_array().map(Vec::as_slice) {
        Some([single]) => single,
        Some(_) => return Throttling::default(),
        None => &value,
    };
    let error = root
        .get("error")
        .or_else(|| root.pointer("/response/error"));
    let Some(details) = error.and_then(|e| e["details"].as_array()) else {
        return Throttling::default();
    };
    let mut model_capacity = false;
    let mut other_reason = false;
    let mut quota_exhausted = false;
    let mut retry_seconds = None;
    let mut add_delay = |value: &Value| {
        if let Some(seconds) = value.as_str().and_then(retry_delay_seconds) {
            retry_seconds =
                Some(retry_seconds.map_or(seconds, |previous: i64| previous.max(seconds)));
        }
    };
    for detail in details {
        match detail["@type"].as_str() {
            Some("type.googleapis.com/google.rpc.ErrorInfo") => {
                if detail["reason"] == "MODEL_CAPACITY_EXHAUSTED" {
                    model_capacity = true;
                } else {
                    other_reason = true;
                }
                quota_exhausted |= matches!(
                    detail["reason"].as_str(),
                    Some(
                        "QUOTA_EXHAUSTED"
                            | "QUOTA_ENDPOINT_EXHAUSTED"
                            | "QUOTA_PRODUCT_EXHAUSTED"
                            | "QUOTA_RECIPE_EXHAUSTED"
                    )
                );
                add_delay(&detail["metadata"]["quotaResetDelay"]);
                add_delay(&detail["metadata"]["quota_reset_delay"]);
            }
            Some("type.googleapis.com/google.rpc.RetryInfo") => {
                add_delay(&detail["retryDelay"]);
                add_delay(&detail["retry_delay"]);
            }
            Some("type.googleapis.com/google.rpc.QuotaFailure") => {
                other_reason = true;
                quota_exhausted = true;
            }
            _ => {}
        }
    }
    Throttling {
        model_capacity: model_capacity && !other_reason,
        quota_exhausted,
        retry_seconds,
    }
}

fn retry_delay_seconds(delay: &str) -> Option<i64> {
    // Google RPC durations are decimal seconds with an optional fractional part.
    let delay = delay.strip_suffix('s')?;
    let (whole, fraction) = match delay.split_once('.') {
        Some((_, "")) => return None,
        Some(parts) => parts,
        None => (delay, ""),
    };
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || fraction.len() > 9
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let seconds = whole.parse::<i64>().ok()?;
    seconds.checked_add(i64::from(fraction.bytes().any(|b| b != b'0')))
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

fn selected_tier(loaded: &Value) -> Option<&str> {
    ["paidTier", "paid_tier", "currentTier", "current_tier"]
        .into_iter()
        .find_map(|key| {
            loaded[key]["id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            ["allowedTiers", "allowed_tiers"]
                .into_iter()
                .filter_map(|key| loaded[key].as_array())
                .flatten()
                .filter(|tier| tier["isDefault"] == true || tier["is_default"] == true)
                .find_map(|tier| tier["id"].as_str().map(str::trim).filter(|s| !s.is_empty()))
        })
}

fn check_eligibility(value: &Value, selected: Option<&str>) -> anyhow::Result<()> {
    for key in ["ineligibleTiers", "ineligible_tiers"] {
        let Some(raw) = value.get(key).filter(|v| !v.is_null()) else {
            continue;
        };
        let tiers = raw
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("Antigravity returned an invalid eligibility list"))?;
        for tier in tiers {
            let tier_id = tier["tierId"].as_str().or_else(|| tier["tier_id"].as_str());
            let code = tier["reasonCode"]
                .as_str()
                .or_else(|| tier["reason_code"].as_str())
                .unwrap_or("INELIGIBLE_TIER");
            if code == "UNSUPPORTED_CLIENT"
                || !matches!((selected, tier_id), (Some(selected), Some(id)) if !id.trim().is_empty() && !selected.eq_ignore_ascii_case(id))
            {
                let message = tier["reasonMessage"]
                    .as_str()
                    .or_else(|| tier["reason_message"].as_str())
                    .unwrap_or("Account is not eligible");
                anyhow::bail!("{code}: {message}");
            }
        }
    }
    anyhow::ensure!(
        value["projectValidationError"].is_null() && value["project_validation_error"].is_null(),
        "Antigravity rejected project validation"
    );
    Ok(())
}

async fn load_code_assist(
    http: &reqwest::Client,
    control: &str,
    token: &str,
) -> anyhow::Result<Value> {
    call(
        http,
        control,
        "loadCodeAssist",
        token,
        json!({"metadata":{"ideType":"ANTIGRAVITY"}, "mode":"FULL_ELIGIBILITY_CHECK"}),
    )
    .await
}

async fn resolve_project_at(
    http: &reqwest::Client,
    control: &str,
    inference: &str,
    token: &str,
) -> anyhow::Result<String> {
    let loaded = load_code_assist(http, control, token).await?;
    let tier = selected_tier(&loaded);
    check_eligibility(&loaded, tier)?;
    if let Some(id) = project(&loaded) {
        return Ok(id);
    }
    let tier =
        tier.ok_or_else(|| anyhow::anyhow!("Antigravity returned no eligible onboarding tier"))?;
    let routed = onboarding_base(&loaded);
    tokio::time::timeout(Duration::from_secs(30), async {
        let base = routed.as_deref().unwrap_or(inference);
        let operation = onboard(http, base, inference, token, tier).await?;
        if let Some(id) = project(&operation["response"]).or_else(|| project(&operation)) {
            return Ok(id);
        }
        // The completed operation can omit the project. Read it from account
        // state once without submitting a second onboarding operation.
        let reloaded = load_code_assist(http, control, token).await?;
        let reloaded_tier = selected_tier(&reloaded).unwrap_or(tier);
        check_eligibility(&loaded, Some(reloaded_tier))?;
        check_eligibility(&reloaded, Some(reloaded_tier))?;
        project(&reloaded).ok_or_else(|| anyhow::anyhow!(
            "Google returned no Antigravity project after onboarding (eligibility: {}, operation response: {}, operation: {}, recheck: {}). Try sending a message in Google Antigravity with the same account, then reconnect in Asale.",
            missing_project_shape(&loaded),
            missing_project_shape(&operation["response"]),
            missing_project_shape(&operation),
            missing_project_shape(&reloaded),
        ))
    })
    .await
    .map_err(|_| anyhow::anyhow!("Antigravity onboarding timed out"))?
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

/// Both login and periodic publication use the account's actual model catalog.
pub async fn discover(http: &reqwest::Client, token: &str) -> anyhow::Result<Account> {
    discover_at(http, INFERENCE, INFERENCE, token).await
}

/// Read model quotas for the already verified Antigravity project.
pub async fn model_quota(http: &reqwest::Client, token: &str, project: &str) -> anyhow::Result<Value> {
    let project = project_id(project).ok_or_else(|| anyhow::anyhow!("missing verified Antigravity project"))?;
    call(http, INFERENCE, "retrieveUserQuota", token, json!({"project": project})).await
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
) -> anyhow::Result<Account> {
    let project = resolve_project_at(http, control, inference, token).await?;
    let value = call(
        http,
        inference,
        "fetchAvailableModels",
        token,
        json!({"project":project}),
    )
    .await?;
    Ok(Account {
        project,
        models: models(&value)?,
    })
}

fn models(value: &Value) -> anyhow::Result<Vec<String>> {
    let map = value["models"]
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Antigravity returned no model catalog"))?;
    let mut ids: Vec<_> = map
        .iter()
        .filter(|(_, entry)| catalog_entry_available(entry))
        .map(|(id, _)| id.trim().trim_start_matches("models/").to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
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

pub fn request(body: &[u8], model: &str, project: &str, task_id: &str) -> anyhow::Result<Vec<u8>> {
    let mut inner: Value = serde_json::from_slice(body)?;
    let obj = inner
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("Antigravity request must be an object"))?;
    obj.remove("model");
    obj.remove("stream");
    obj.remove("safetySettings");
    let claude = model.contains("claude");
    if let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            if let Some(declarations) = tool
                .get_mut("functionDeclarations")
                .and_then(Value::as_array_mut)
            {
                for declaration in declarations {
                    let Some(fields) = declaration.as_object_mut() else {
                        continue;
                    };
                    let schema = fields
                        .remove("parametersJsonSchema")
                        .or_else(|| fields.remove("parameters"))
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({"type":"object"}));
                    fields.insert(
                        "parameters".into(),
                        tool_schema(&schema, &schema, claude, 0)?,
                    );
                }
            }
        }
        if claude
            && obj
                .get("toolConfig")
                .and_then(|v| v.pointer("/functionCallingConfig/mode"))
                .and_then(Value::as_str)
                .is_none_or(|mode| mode == "AUTO")
        {
            obj.insert(
                "toolConfig".into(),
                json!({"functionCallingConfig":{"mode":"VALIDATED"}}),
            );
        }
    }
    // Conversation content, rather than the task id, keeps retries on one session.
    if !obj.contains_key("sessionId") {
        use sha2::{Digest, Sha256};
        let first_turn = obj
            .get("contents")
            .and_then(Value::as_array)
            .and_then(|v| v.first())
            .cloned()
            .unwrap_or(Value::Null);
        let digest = Sha256::digest(serde_json::to_vec(&first_turn)?);
        // Match the reference client's signed 64-bit decimal session identifier.
        let number =
            u64::from_be_bytes(digest[..8].try_into().expect("eight bytes")) & i64::MAX as u64;
        let session = format!("-{number}");
        obj.insert("sessionId".into(), json!(session));
    }
    Ok(serde_json::to_vec(
        &json!({"model":model.trim_start_matches("models/"),
        "project":project, "userAgent":"antigravity", "requestType":"agent",
        "requestId":format!("agent-{task_id}"), "request":inner}),
    )?)
}

/// Translate schema nodes only. Keys in conversation arguments and property
/// names (including "default", "type", etc.) must never be treated as keywords.
/// Like CLIProxyAPI, retain unsupported constraints as description hints.
fn tool_schema(value: &Value, root: &Value, claude: bool, depth: usize) -> anyhow::Result<Value> {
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
        let mut resolved = tool_schema(target, root, claude, depth + 1)?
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
            .map(|v| tool_schema(&v, root, claude, depth + 1))
            .collect::<anyhow::Result<_>>()?;
        if nullable {
            node.insert("nullable".into(), json!(true));
        }
        if key != "allOf" && branches.len() > 1 && !claude {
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
    // A positive allow-list keeps unsupported protobuf fields off the wire.
    let keys: Vec<String> = node.keys().cloned().collect();
    for key in keys {
        if !matches!(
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
            *schema = tool_schema(schema, root, claude, depth + 1)?;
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
            tool_schema(&items, root, claude, depth + 1)?,
        );
    }
    if let Some(required) = node.remove("required").and_then(|v| v.as_array().cloned()) {
        let valid: Vec<Value> = required
            .into_iter()
            .filter(|v| {
                v.as_str()
                    .is_some_and(|k| node.get("properties").and_then(|p| p.get(k)).is_some())
            })
            .collect();
        if !valid.is_empty() {
            node.insert("required".into(), json!(valid));
        }
    }
    if claude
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
    fn structured_throttle_separates_capacity_from_quota_and_keeps_the_longest_delay() {
        let capacity = json!({"@type":"type.googleapis.com/google.rpc.ErrorInfo", "reason":"MODEL_CAPACITY_EXHAUSTED"});
        let retry =
            json!({"@type":"type.googleapis.com/google.rpc.RetryInfo", "retryDelay":"12.125s"});
        let quota = json!({"@type":"type.googleapis.com/google.rpc.ErrorInfo", "reason":"QUOTA_EXHAUSTED", "metadata":{"quotaResetDelay":"120s"}});
        let throttle = throttling(
            &json!([{"response":{"error":{"details":[capacity.clone(), retry.clone()]}}}])
                .to_string(),
        );
        assert!(throttle.model_capacity);
        assert_eq!(throttle.reset_at(Some(4), 1_000), Some(1_013));
        assert_eq!(throttle.reset_at(Some(21), 1_000), Some(1_021));

        let throttle =
            throttling(&json!({"error":{"details":[capacity, retry, quota]}}).to_string());
        assert!(!throttle.model_capacity);
        assert!(throttle.quota_exhausted);
        assert_eq!(throttle.reset_at(Some(21), 1_000), Some(1_120));

        let generic = throttling(r#"{"error":{"message":"MODEL_CAPACITY_EXHAUSTED"}}"#);
        assert!(!generic.model_capacity);
        assert_eq!(generic.reset_at(None, 1_000), None);
    }

    #[test]
    fn onboarding_selects_a_granted_tier_and_requires_a_safe_operation_path() {
        assert_eq!(selected_tier(&json!({})), None);
        assert_eq!(
            selected_tier(
                &json!({"currentTier":{"id":"active-tier"},"allowedTiers":[{"id":"default-tier","isDefault":true}]})
            ),
            Some("active-tier")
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
        assert!(tool_schema(&cyclic, &cyclic, true, 0).is_err());
    }

    #[test]
    fn envelope_preserves_tools_and_thought_signatures() {
        let input = br#"{"model":"ignored","stream":true,"contents":[{"role":"model","parts":[{"functionCall":{"name":"read","args":{}},"thoughtSignature":"upstream-signature"}]}],"tools":[{"functionDeclarations":[{"name":"read"}]}]}"#;
        let value: Value =
            serde_json::from_slice(&request(input, "models/claude-sonnet-4-5", "p", "t").unwrap())
                .unwrap();
        assert_eq!(value["userAgent"], "antigravity");
        assert_eq!(value["model"], "claude-sonnet-4-5");
        assert_eq!(
            value["request"]["contents"][0]["parts"][0]["thoughtSignature"],
            "upstream-signature"
        );
        assert!(value["request"].get("stream").is_none());
        assert_eq!(
            value["request"]["tools"][0]["functionDeclarations"][0]["name"],
            "read"
        );
        let retry: Value =
            serde_json::from_slice(&request(input, "claude-sonnet-4-5", "p", "retry").unwrap())
                .unwrap();
        assert_eq!(value["request"]["sessionId"], retry["request"]["sessionId"]);
        assert!(
            value["request"]["sessionId"]
                .as_str()
                .unwrap()
                .parse::<i64>()
                .unwrap()
                <= 0
        );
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
                discover_at(&http, &base, &base, "test"),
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
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "UNSUPPORTED_CLIENT: migrate");
        server.await.unwrap();
    }
}

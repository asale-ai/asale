//! Antigravity（Cloud Code / aicode 后端）错误语义。
//!
//! 逐条移植自 CLIProxyAPI `internal/runtime/executor/helps/*` 与 antigravity
//! executor：in-band RPC 错误、策略拒绝（TOS/封号/计费）、硬配额识别、429 决策、
//! TPU 瞬时故障同账号微重试、retry 延迟解析（含 240s 天花板与截断 JSON）。
//!
//! 与 Go 版的已知差异：gjson 能从无效 JSON 里"部分读取"字段，这里无效 JSON 一律
//! 视为读不到；重复键 gjson 取第一个、serde 取最后一个；数字 String() 用
//! serde 的规范化文本而非原始文本。

use std::borrow::Cow;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use regex::Regex;
use reqwest::header::HeaderMap;
use serde_json::Value;

/// 同账号 TPU/瞬时故障微重试上限。
pub const MAX_TPU_RETRIES: u32 = 3;
/// 服务端给的重试延迟超过它就不再在本账号上等。
pub const CEILING: Duration = Duration::from_secs(240);
/// 429 中小于它的延迟视为"立刻重试"。
pub const INSTANT: Duration = Duration::from_secs(3);
/// 429 中小于它的延迟视为"短冷却"。
pub const SHORT: Duration = Duration::from_secs(300);

const ERROR_INFO: &str = "type.googleapis.com/google.rpc.ErrorInfo";
const RETRY_INFO: &str = "type.googleapis.com/google.rpc.RetryInfo";
const QUOTA_FAILURE: &str = "type.googleapis.com/google.rpc.QuotaFailure";
const HELP: &str = "type.googleapis.com/google.rpc.Help";
const LOCALIZED_MESSAGE: &str = "type.googleapis.com/google.rpc.LocalizedMessage";
const AICODE_DOMAIN: &str = "aicode.googleapis.com";
const SCOPE_MARKER: &str = "ACCESS_TOKEN_SCOPE_INSUFFICIENT";

// ---------------------------------------------------------------------------
// gjson 风格的小工具
// ---------------------------------------------------------------------------

/// `a.b.0.c` 路径取值：对象按键、数组按下标（与 gjson 一致，对象上 "0" 也按键查）。
fn get<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    for seg in path.split('.') {
        cur = match cur {
            Value::Object(m) => m.get(seg)?,
            Value::Array(a) => a.get(seg.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// 模拟 gjson `Result.String()`。
fn gstr(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn gstr_at(v: &Value, path: &str) -> String {
    gstr(get(v, path))
}

fn parse_json(b: &[u8]) -> Option<Value> {
    serde_json::from_slice(b).ok()
}

fn details_at<'a>(v: &'a Value, path: &str) -> &'a [Value] {
    match get(v, path) {
        Some(Value::Array(a)) => a.as_slice(),
        _ => &[],
    }
}

fn type_trimmed(detail: &Value) -> String {
    gstr(get(detail, "@type")).trim().to_string()
}

// ---------------------------------------------------------------------------
// 基础映射
// ---------------------------------------------------------------------------

/// `[{"error":…}]` 形态的错误体取第 0 个对象的原始字节；其余原样返回。
pub fn unwrap_rpc(body: &[u8]) -> &[u8] {
    let t = body.trim_ascii();
    if !t.starts_with(b"[") {
        return body;
    }
    let rest = &t[1..];
    let lead = rest.len() - rest.trim_ascii_start().len();
    let mut it = serde_json::Deserializer::from_slice(rest).into_iter::<Value>();
    match it.next() {
        Some(Ok(Value::Object(_))) => {
            let end = it.byte_offset();
            &rest[lead..end]
        }
        _ => body,
    }
}

/// google.rpc 状态（数字或名字）→ HTTP 状态码；未知为 502。
pub fn map_rpc_status(code: i64, status: &str) -> u16 {
    if (400..=599).contains(&code) {
        return code as u16;
    }
    let by_code = match code {
        1 => Some(499),
        2 => Some(500),
        3 => Some(400),
        4 => Some(504),
        5 => Some(404),
        6 => Some(409),
        7 => Some(403),
        8 => Some(429),
        9 => Some(400),
        10 => Some(409),
        11 => Some(400),
        12 => Some(501),
        13 => Some(500),
        14 => Some(503),
        15 => Some(500),
        16 => Some(401),
        _ => None,
    };
    if let Some(c) = by_code {
        return c;
    }
    match status.trim().to_uppercase().as_str() {
        "CANCELLED" => 499,
        "INVALID_ARGUMENT" | "FAILED_PRECONDITION" | "OUT_OF_RANGE" => 400,
        "UNAUTHENTICATED" => 401,
        "PERMISSION_DENIED" => 403,
        "NOT_FOUND" => 404,
        "ALREADY_EXISTS" | "ABORTED" => 409,
        "RESOURCE_EXHAUSTED" => 429,
        "UNKNOWN" | "INTERNAL" | "DATA_LOSS" => 500,
        "UNIMPLEMENTED" => 501,
        "UNAVAILABLE" => 503,
        "DEADLINE_EXCEEDED" => 504,
        _ => 502,
    }
}

// ---------------------------------------------------------------------------
// 瞬时故障标记
// ---------------------------------------------------------------------------

const TPU_MARKERS: &[&str] = &[
    "prefill_queue_overloaded",
    "overloaded prefill queue",
    "prefill_queue_preempted",
    "overloaded local recovery queue",
    "overloaded_too_many_retries_per_request",
    "overloaded_too_many_retries_per_stub",
    "thread is cancelled before we get prefill results",
    "pony address resolution failed",
    "decode_preempted",
    "preempted out of decode queue",
    "tpu device returned error",
    "tpu_execute_error",
    "throttled_task_limit",
    "incomplete envelope: unexpected eof",
    "model unreachable due to incomplete envelope: unexpected eof",
];

const PLAIN_502_MARKERS: &[&str] = &[
    "502 bad gateway",
    "502: bad gateway",
    "http 502",
    "status 502",
    "code 502)",
    "code: 502",
];

fn contains_any_lower(text: &str, markers: &[&str]) -> bool {
    let lower = text.to_lowercase();
    markers.iter().any(|m| lower.contains(m))
}

/// 错误体里出现 TPU / 队列抢占类瞬时故障。
pub fn is_tpu_retryable(body: &[u8]) -> bool {
    !body.is_empty() && contains_any_lower(&String::from_utf8_lossy(body), TPU_MARKERS)
}

/// 传输层错误文本里的 TPU 标记（调用方须先排除取消）。
pub fn is_tpu_retryable_err(err: &str) -> bool {
    contains_any_lower(err, TPU_MARKERS)
}

/// 纯文本 502（前置网关吐的 Bad Gateway）。
pub fn is_plain_502(body: &[u8]) -> bool {
    !body.is_empty() && contains_any_lower(&String::from_utf8_lossy(body), PLAIN_502_MARKERS)
}

/// 400/in-band 的 "incomplete envelope: unexpected eof"（后端流被截断，可重试）。
pub fn is_incomplete_envelope_eof(status: u16, body: &[u8]) -> bool {
    const MARK: &str = "incomplete envelope: unexpected eof";
    if (status != 0 && status != 400) || body.is_empty() {
        return false;
    }
    let u = unwrap_rpc(body).trim_ascii();
    let Some(root) = parse_json(u) else {
        return String::from_utf8_lossy(u).to_lowercase().contains(MARK);
    };
    if !u.starts_with(b"{") {
        return false;
    }
    let err = match get(&root, "error") {
        Some(e @ Value::Object(_)) => e,
        _ => match get(&root, "response.error") {
            Some(e @ Value::Object(_)) => e,
            _ => &root,
        },
    };
    let Some(Value::String(msg)) = err.get("message") else {
        return false;
    };
    if !msg.to_lowercase().contains(MARK) {
        return false;
    }
    let code_ok = match err.get("code") {
        None | Some(Value::Null) => true,
        Some(Value::Number(n)) => n
            .as_f64()
            .is_some_and(|f| f.fract() == 0.0 && (f == 2.0 || f == 3.0 || f == 400.0)),
        Some(Value::String(s)) => matches!(
            s.trim().to_uppercase().as_str(),
            "2" | "3" | "400" | "UNKNOWN" | "INVALID_ARGUMENT"
        ),
        _ => false,
    };
    let status_ok = match err.get("status") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => {
            matches!(s.trim().to_uppercase().as_str(), "" | "UNKNOWN" | "INVALID_ARGUMENT")
        }
        _ => false,
    };
    code_ok && status_ok
}

// ---------------------------------------------------------------------------
// 硬配额（日配额 / 计费上限 / 个人额度）识别
// ---------------------------------------------------------------------------

const HARD_QUOTA_MARKERS: &[&str] = &[
    "per day",
    "billing account",
    "individual quota reached",
    "generate_content_tokens_per_model_per_user",
    "https://one.google.com/ai",
    "https://aistudio.google.com/docs/billing#project-spend-caps",
    "https://aistudio.google.com/docs/billing#tier-spend-caps",
    "https://aistudio.google.com/docs/billing#prepay",
    "https://ai.google.dev/gemini-api/docs/billing#project-spend-caps",
    "https://ai.google.dev/gemini-api/docs/billing#tier-spend-caps",
    "https://ai.google.dev/gemini-api/docs/billing#prepay",
    "https://ai.studio/spend",
    "https://ai.studio/billing",
    "https://ai.studio/projects",
];

const QUOTA_KEYWORDS_429: &[&str] = &[
    "quota_exhausted",
    "quota exhausted",
    "quota_endpoint_exhausted",
    "quota_product_exhausted",
    "quota_recipe_exhausted",
    "gemini_enterprise_user_quota_exhausted",
    "per day",
    "daily",
    "billing account",
    "individual quota reached",
];

fn re_daily_host() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)[a-z0-9.-]*daily[a-z0-9.-]*\.googleapis\.com|(?-u:\b)daily-cloudcode-pa(?-u:\b)",
        )
        .expect("daily host regex")
    })
}

fn re_daily_camel() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?:^|[^A-Za-z0-9])Daily[A-Z]|[A-Za-z0-9]Daily(?:[A-Z]|$|[^a-z0-9])")
            .expect("daily camel regex")
    })
}

fn re_daily_snake() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[^a-z0-9])daily_|_daily(?:$|[^a-z0-9])").expect("daily snake regex")
    })
}

/// 去掉 `daily-cloudcode-pa.googleapis.com` 这类主机名，免得被当成"日配额"。
fn strip_daily_hosts(text: &str) -> Cow<'_, str> {
    if !text.to_lowercase().contains("daily") {
        return Cow::Borrowed(text);
    }
    re_daily_host().replace_all(text, " ")
}

/// 小写文本里独立成词的 "daily"。
fn contains_standalone_daily_word(lower: &str) -> bool {
    let b = lower.as_bytes();
    let mut from = 0;
    while let Some(p) = lower[from..].find("daily") {
        let i = from + p;
        let end = i + 5;
        let before_ok = i == 0 || {
            let c = b[i - 1];
            !(c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b'/'))
        };
        let after_ok = end >= b.len() || {
            let c = b[end];
            !(c.is_ascii_alphanumeric()
                || c == b'_'
                || c == b'-'
                || (c == b'.' && end + 1 < b.len() && b[end + 1].is_ascii_alphabetic()))
        };
        if before_ok && after_ok {
            return true;
        }
        from = i + 1;
    }
    false
}

/// 结构化字段（reason / quota_metric 等）里的 daily 记号：大小写敏感的驼峰边界。
fn contains_daily_quota_token(text: &str) -> bool {
    let b = text.as_bytes();
    if b.len() < 5 {
        return false;
    }
    for i in 0..=b.len() - 5 {
        let tok = &b[i..i + 5];
        if !tok.eq_ignore_ascii_case(b"daily") {
            continue;
        }
        let mut valid_before = true;
        if i > 0 {
            let p = b[i - 1];
            if p.is_ascii_alphanumeric() {
                valid_before = (p.is_ascii_lowercase() && tok[0].is_ascii_uppercase())
                    || ((p.is_ascii_uppercase() || p.is_ascii_digit())
                        && tok[0].is_ascii_uppercase()
                        && tok[1].is_ascii_lowercase());
            } else if p == b'.' {
                valid_before = false;
            }
        }
        let end = i + 5;
        let mut valid_after = true;
        if end < b.len() {
            let n = b[end];
            if n.is_ascii_alphanumeric() {
                valid_after = tok[4].is_ascii_lowercase() && n.is_ascii_uppercase();
            } else if n == b'.' && end + 1 < b.len() && b[end + 1].is_ascii_alphabetic() {
                valid_after = false;
            }
        }
        if valid_before && valid_after {
            return true;
        }
    }
    false
}

fn structured_hard_marker(text: &str) -> bool {
    let s = strip_daily_hosts(text);
    if contains_daily_quota_token(&s) {
        return true;
    }
    let lower = s.to_lowercase();
    HARD_QUOTA_MARKERS.iter().any(|m| lower.contains(m))
}

fn text_hard_marker(text: &str) -> bool {
    let s = strip_daily_hosts(text);
    let lower = s.to_lowercase();
    if contains_standalone_daily_word(&lower)
        || re_daily_camel().is_match(&s)
        || re_daily_snake().is_match(&s)
    {
        return true;
    }
    HARD_QUOTA_MARKERS.iter().any(|m| lower.contains(m))
}

/// 429 是不是"今天/本计费周期用完了"（换账号也没用的那种要停售，不是限速）。
pub fn is_hard_quota_message(body: &[u8]) -> bool {
    let u = unwrap_rpc(body).trim_ascii();
    if u.is_empty() {
        return false;
    }
    let Some(root) = parse_json(u) else {
        return text_hard_marker(&String::from_utf8_lossy(u));
    };
    if !u.starts_with(b"{") {
        return false;
    }
    for path in ["error.message", "response.error.message", "message"] {
        if let Some(Value::String(s)) = get(&root, path) {
            if text_hard_marker(s) {
                return true;
            }
        }
    }
    for path in ["error.details", "response.error.details"] {
        for d in details_at(&root, path) {
            let hit = match type_trimmed(d).as_str() {
                ERROR_INFO => {
                    ["reason", "metadata.quota_metric", "metadata.quota_limit"]
                        .iter()
                        .any(|p| structured_hard_marker(&gstr_at(d, p)))
                        || text_hard_marker(&gstr_at(d, "metadata.description"))
                }
                QUOTA_FAILURE => details_at(d, "violations").iter().any(|v| {
                    ["quotaId", "quota_id", "quotaMetric", "quota_metric", "subject"]
                        .iter()
                        .any(|p| structured_hard_marker(&gstr_at(v, p)))
                        || text_hard_marker(&gstr_at(v, "description"))
                }),
                HELP => details_at(d, "links").iter().any(|l| {
                    text_hard_marker(&gstr_at(l, "url")) || text_hard_marker(&gstr_at(l, "description"))
                }),
                LOCALIZED_MESSAGE => text_hard_marker(&gstr_at(d, "message")),
                _ => false,
            };
            if hit {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// 策略拒绝（ErrorInfo.reason）
// ---------------------------------------------------------------------------

/// 计费 / 额度类的硬拒绝：账号本身没钱或到上限，冷却也不会好。
pub fn is_hard_billing_reason(reason: &str) -> bool {
    matches!(
        reason.trim().to_uppercase().as_str(),
        "MONETIZATION_DENIED"
            | "USER_SPEND_CAP_EXCEEDED"
            | "USER_SPEND_CAP_EXHAUSTED"
            | "PREPAID_BALANCE_EXCEEDED"
            | "PREPAID_BALANCE_EXHAUSTED"
            | "PROJECT_SPEND_CAP_EXCEEDED"
            | "PROJECT_SPEND_CAP_EXHAUSTED"
            | "INSUFFICIENT_CREDITS"
            | "INSUFFICIENT_G1_CREDITS_BALANCE"
            | "GEMINI_ENTERPRISE_USER_QUOTA_EXCEEDED"
            | "GEMINI_ENTERPRISE_USER_QUOTA_EXHAUSTED"
            | "CREDITS_EXHAUSTED"
            | "FREE_TIER_LIMIT_EXCEEDED"
            | "FREE_TIER_LIMIT_EXHAUSTED"
            | "BILLING_ACCOUNT_SPEND_CAP_EXCEEDED"
            | "BILLING_ACCOUNT_SPEND_CAP_EXHAUSTED"
            | "BILLING_ACCOUNT_SPEND_LIMIT_EXCEEDED"
            | "BILLING_ACCOUNT_SPEND_LIMIT_EXHAUSTED"
    )
}

/// aicode 的"严格拒绝"原因：出现即说明不是 scope / 地区问题。
pub fn is_strict_denial_reason(reason: &str) -> bool {
    matches!(
        reason.trim().to_uppercase().as_str(),
        "ACCOUNT_SUSPENDED"
            | "SERVICE_SUSPENDED"
            | "USER_SUSPENDED"
            | "ACCOUNT_DISABLED"
            | "USER_DISABLED"
            | "TOS_VIOLATION"
            | "AI_POLICY_REQUIRED"
            | "AI_POLICY_SOFT_BLOCK_BANNER"
            | "AI_POLICY_SOFT_BLOCK_CLI"
            | "VALIDATION_REQUIRED"
            | "UNSUPPORTED_CLIENT"
            | "MONETIZATION_DENIED"
            | "GEMINI_ENTERPRISE_LICENSE_NOT_VALID"
            | "GEMINI_ENTERPRISE_LICENSE_REQUIRED"
            | "INELIGIBLE_ACCOUNT"
            | "INELIGIBLE_BYOM_DOWNGRADE"
            | "ACCOUNT_NOT_ELIGIBLE_FOR_FREE_TIER"
            | "BILLING_DISABLED"
            | "CONSUMER_INVALID"
            | "SERVICE_DISABLED"
            | "API_KEY_INVALID"
            | "INVALID_API_KEY"
            | "ACCESS_TOKEN_EXPIRED"
            | "AUTH_FAILED"
            | "UNAUTHENTICATED"
            | "PREPAID_BALANCE_EXCEEDED"
            | "PREPAID_BALANCE_EXHAUSTED"
            | "INSUFFICIENT_CREDITS"
            | "CREDITS_EXHAUSTED"
            | "INSUFFICIENT_G1_CREDITS_BALANCE"
            | "FREE_TIER_LIMIT_EXCEEDED"
            | "FREE_TIER_LIMIT_EXHAUSTED"
            | "GEMINI_ENTERPRISE_USER_QUOTA_EXCEEDED"
            | "GEMINI_ENTERPRISE_USER_QUOTA_EXHAUSTED"
            | "PROJECT_DISABLED"
            | "USER_SPEND_CAP_EXCEEDED"
            | "USER_SPEND_CAP_EXHAUSTED"
            | "PROJECT_SPEND_CAP_EXCEEDED"
            | "PROJECT_SPEND_CAP_EXHAUSTED"
            | "BILLING_ACCOUNT_SPEND_CAP_EXCEEDED"
            | "BILLING_ACCOUNT_SPEND_CAP_EXHAUSTED"
            | "BILLING_ACCOUNT_SPEND_LIMIT_EXCEEDED"
            | "BILLING_ACCOUNT_SPEND_LIMIT_EXHAUSTED"
            | "SECURITY_POLICY_VIOLATED"
            | "ACCOUNT_STATE_INVALID"
            | "USER_PROJECT_DENIED"
    )
}

/// 返回 (凭据终止, 请求终止)：凭据终止=这个账号不能再用；请求终止=这个请求换号也没用。
pub fn classify_policy_reason(reason: &str) -> (bool, bool) {
    let r = reason.trim().to_uppercase();
    if is_hard_billing_reason(&r) {
        return (true, false);
    }
    match r.as_str() {
        "ACCOUNT_SUSPENDED"
        | "SERVICE_SUSPENDED"
        | "USER_SUSPENDED"
        | "ACCOUNT_DISABLED"
        | "USER_DISABLED"
        | "PROJECT_DISABLED"
        | "GEMINI_ENTERPRISE_LICENSE_NOT_VALID"
        | "GEMINI_ENTERPRISE_LICENSE_REQUIRED"
        | "INELIGIBLE_ACCOUNT"
        | "INELIGIBLE_BYOM_DOWNGRADE"
        | "ACCOUNT_NOT_ELIGIBLE_FOR_FREE_TIER"
        | "BILLING_DISABLED"
        | "CONSUMER_INVALID"
        | "SERVICE_DISABLED"
        | "API_KEY_INVALID"
        | "INVALID_API_KEY"
        | "AUTH_FAILED"
        | "UNAUTHENTICATED"
        | "ACCESS_TOKEN_EXPIRED"
        | "SECURITY_POLICY_VIOLATED"
        | "ACCOUNT_STATE_INVALID"
        | "USER_PROJECT_DENIED" => (true, false),
        "UNSUPPORTED_CLIENT"
        | "AI_POLICY_REQUIRED"
        | "AI_POLICY_SOFT_BLOCK_BANNER"
        | "AI_POLICY_SOFT_BLOCK_CLI" => (false, true),
        "TOS_VIOLATION" | "VALIDATION_REQUIRED" => (true, true),
        _ => (false, false),
    }
}

fn denial_priority(reason: &str, domain: &str) -> i32 {
    let base = match reason {
        "TOS_VIOLATION" => 30,
        "AI_POLICY_REQUIRED"
        | "AI_POLICY_SOFT_BLOCK_BANNER"
        | "AI_POLICY_SOFT_BLOCK_CLI"
        | "VALIDATION_REQUIRED"
        | "SECURITY_POLICY_VIOLATED"
        | "ACCOUNT_SUSPENDED"
        | "SERVICE_SUSPENDED"
        | "USER_SUSPENDED"
        | "USER_DISABLED"
        | "ACCOUNT_DISABLED" => 20,
        "PROJECT_DISABLED" => 15,
        "CONSUMER_INVALID" | "AUTH_FAILED" | "UNAUTHENTICATED" => 5,
        "ACCESS_TOKEN_EXPIRED" => 0,
        _ => 10,
    };
    base + i32::from(domain == AICODE_DOMAIN)
}

#[derive(Debug, Clone)]
struct ReasonInfo {
    reason: String,
    domain: String,
    metadata: Option<Value>,
    untyped: bool,
}

/// 遍历 error.details / response.error.details / details 中的 ErrorInfo。
fn visit_infos(body: &[u8]) -> Vec<ReasonInfo> {
    let Some(root) = parse_json(body.trim_ascii()) else {
        return Vec::new();
    };
    let objects: Vec<&Value> = match &root {
        Value::Array(a) => a.iter().filter(|v| v.is_object()).collect(),
        v @ Value::Object(_) => vec![v],
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for obj in objects {
        for path in ["error.details", "response.error.details", "details"] {
            for d in details_at(obj, path) {
                let reason = match get(d, "reason") {
                    Some(Value::String(s)) => s.trim().to_uppercase(),
                    _ => String::new(),
                };
                match get(d, "@type") {
                    None => {
                        if is_strict_denial_reason(&reason) {
                            out.push(ReasonInfo {
                                reason,
                                domain: String::new(),
                                metadata: None,
                                untyped: true,
                            });
                        }
                    }
                    Some(Value::String(t)) if t == ERROR_INFO => {
                        let domain = gstr_at(d, "domain").trim().to_string();
                        let metadata = get(d, "metadata").cloned();
                        let suspended = metadata
                            .as_ref()
                            .map(|m| gstr_at(m, "service_suspended_enforcement_id").trim().to_string())
                            .unwrap_or_default();
                        let extra = reason != "SERVICE_SUSPENDED" && !suspended.is_empty();
                        out.push(ReasonInfo {
                            reason,
                            domain: domain.clone(),
                            metadata: metadata.clone(),
                            untyped: false,
                        });
                        if extra {
                            out.push(ReasonInfo {
                                reason: "SERVICE_SUSPENDED".into(),
                                domain,
                                metadata,
                                untyped: false,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

/// 策略拒绝的代表原因与终止范围。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PolicyError {
    pub reason: String,
    pub cred_terminal: bool,
    pub req_terminal: bool,
}

impl PolicyError {
    pub fn is_terminal(&self) -> bool {
        self.cred_terminal || self.req_terminal
    }
}

pub fn parse_policy_error(body: &[u8]) -> PolicyError {
    let mut out = PolicyError::default();
    let mut best: Option<(i32, bool)> = None;
    for info in visit_infos(body).into_iter().filter(|i| !i.untyped) {
        let (cred, req) = classify_policy_reason(&info.reason);
        if !cred && !req {
            continue;
        }
        out.cred_terminal |= cred;
        out.req_terminal |= req;
        let p = denial_priority(&info.reason, &info.domain);
        let replace = match best {
            None => true,
            Some((bp, breq)) => p > bp || (p == bp && req && !breq),
        };
        if replace {
            best = Some((p, req));
            out.reason = info.reason;
        }
    }
    out
}

pub fn has_hard_billing_reason(body: &[u8]) -> bool {
    visit_infos(body)
        .iter()
        .any(|i| !i.untyped && is_hard_billing_reason(&i.reason))
}

#[derive(Debug, Clone, Default)]
struct Summary {
    has_error_info: bool,
    reasons: Vec<String>,
    strict_reason: String,
    scope_insufficient: bool,
    location_not_eligible: bool,
    detected_location: String,
}

fn summarize(body: &[u8]) -> Summary {
    let mut s = Summary::default();
    let mut strict_priority = i32::MIN;
    let mut saw_aicode = false;
    for info in visit_infos(body) {
        if is_strict_denial_reason(&info.reason) {
            let p = denial_priority(&info.reason, &info.domain);
            if s.strict_reason.is_empty() || p > strict_priority {
                s.strict_reason = info.reason.clone();
                strict_priority = p;
            }
        }
        if info.untyped {
            continue;
        }
        s.has_error_info = true;
        if !info.reason.is_empty() {
            s.reasons.push(info.reason.clone());
        }
        let is_aicode = info.domain == AICODE_DOMAIN;
        if is_aicode && !saw_aicode {
            saw_aicode = true;
            s.scope_insufficient = false;
            s.location_not_eligible = false;
            s.detected_location.clear();
        } else if saw_aicode && !is_aicode {
            continue;
        }
        match info.reason.as_str() {
            "ACCESS_TOKEN_SCOPE_INSUFFICIENT" | "INVALID_SCOPE" => s.scope_insufficient = true,
            "LOCATION_NOT_ELIGIBLE" => {
                s.location_not_eligible = true;
                if s.detected_location.is_empty() {
                    if let Some(m) = &info.metadata {
                        s.detected_location = gstr_at(m, "detected_location").trim().to_string();
                    }
                }
            }
            _ => {}
        }
    }
    if !s.strict_reason.is_empty() {
        s.scope_insufficient = false;
        s.location_not_eligible = false;
        s.detected_location.clear();
    }
    s
}

// ---------------------------------------------------------------------------
// In-band RPC 错误（HTTP 200 里夹的 error）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScopeKind {
    #[default]
    None,
    ErrorInfo,
    OAuthInvalidScope,
    UnstructuredText,
}

#[derive(Debug, Clone, Default)]
pub struct InBandError {
    pub code: i64,
    pub status: String,
    pub raw_status: String,
    pub status_numeric: bool,
    pub message: String,
    pub has_error_info: bool,
    pub has_strict_denial: bool,
    pub strict_reason: String,
    pub reasons: Vec<String>,
    pub scope_insufficient: bool,
    pub scope_kind: ScopeKind,
    pub location_not_eligible: bool,
    pub detected_location: String,
}

impl InBandError {
    /// 映射成 HTTP 状态；严格拒绝没有 code/status 时按 403。
    #[allow(dead_code)] // 流式路径的带内错误尚未接入（见 docs/ANTIGRAVITY.md）
    pub fn http_status(&self) -> u16 {
        if self.code == 0 && self.status.is_empty() && self.has_strict_denial {
            return 403;
        }
        map_rpc_status(self.code, &self.status)
    }

    fn apply(&mut self, s: &Summary) {
        self.has_error_info = s.has_error_info;
        self.has_strict_denial = !s.strict_reason.is_empty();
        self.strict_reason = s.strict_reason.clone();
        self.reasons = s.reasons.clone();
        self.location_not_eligible = s.location_not_eligible;
        self.detected_location = s.detected_location.clone();
    }
}

fn re_exact_number() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?$").expect("number regex")
    })
}

/// 十进制文本精确转 i64：有非零小数或越界即失败。
fn exact_decimal_i64(s: &str) -> Option<i64> {
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let (mant, exp) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], s[i + 1..].parse::<i64>().ok()?),
        None => (s, 0),
    };
    let (ip, fp) = mant.split_once('.').unwrap_or((mant, ""));
    let joined = format!("{ip}{fp}");
    let mut scale = exp.checked_sub(fp.len() as i64)?;
    let digits = joined.trim_start_matches('0');
    if digits.is_empty() {
        return Some(0);
    }
    let trimmed = digits.trim_end_matches('0');
    scale = scale.checked_add((digits.len() - trimmed.len()) as i64)?;
    if scale < 0 || trimmed.len() as i64 + scale > 19 {
        return None;
    }
    let mut v: i128 = trimmed.parse().ok()?;
    for _ in 0..scale {
        v *= 10;
    }
    i64::try_from(if neg { -v } else { v }).ok()
}

fn parse_exact_json_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return Some(i);
            }
            if n.as_u64().is_some() {
                return None;
            }
            let text = n.to_string();
            re_exact_number().is_match(&text).then(|| exact_decimal_i64(&text)).flatten()
        }
        Value::String(s) if re_exact_number().is_match(s) => exact_decimal_i64(s),
        _ => None,
    }
}

fn has_non_empty_rpc_error_fields(m: &serde_json::Map<String, Value>) -> bool {
    m.iter().any(|(k, v)| {
        if v.is_null() || (k == "code" && parse_exact_json_i64(v) == Some(0)) {
            return false;
        }
        match v {
            Value::String(s) => !s.trim().is_empty(),
            Value::Number(_) | Value::Bool(_) | Value::Object(_) => true,
            Value::Array(a) => !a.is_empty(),
            Value::Null => false,
        }
    })
}

/// 解析 2xx 响应里夹带的 RPC 错误；没有错误返回 None。
pub fn parse_in_band(body: &[u8]) -> Option<InBandError> {
    let t = body.trim_ascii();
    let root = parse_json(t)?;
    let obj = match &root {
        Value::Object(_) => &root,
        Value::Array(a) => match a.first() {
            Some(v @ Value::Object(_)) => v,
            _ => return None,
        },
        _ => return None,
    };
    let info = summarize(t);
    let mut err_node = obj.get("error").filter(|v| !v.is_null());
    if err_node.is_none() {
        if let Some(resp @ Value::Object(_)) = obj.get("response") {
            err_node = resp.get("error").filter(|v| !v.is_null());
        }
    }
    let err_node = match err_node {
        Some(e) => e,
        None => {
            let has_details = matches!(obj.get("details"), Some(Value::Array(_)));
            if !has_details && info.strict_reason.is_empty() {
                return None;
            }
            obj
        }
    };
    let mut e = InBandError::default();
    if !err_node.is_object() && !info.strict_reason.is_empty() {
        e.has_error_info = info.has_error_info;
        e.has_strict_denial = true;
        e.strict_reason = info.strict_reason.clone();
        e.reasons = info.reasons.clone();
        return Some(e);
    }
    match err_node {
        Value::String(s) => {
            if s.is_empty() {
                return None;
            }
            if s.eq_ignore_ascii_case("invalid_scope") {
                e.code = 400;
                e.status = "INVALID_SCOPE".into();
                e.raw_status = e.status.clone();
                e.message = s.clone();
                e.scope_insufficient = true;
                e.scope_kind = ScopeKind::OAuthInvalidScope;
            } else {
                e.status = s.clone();
                e.raw_status = s.clone();
                e.message = s.clone();
                if s.to_uppercase().contains(SCOPE_MARKER) {
                    e.scope_insufficient = true;
                    e.scope_kind = ScopeKind::UnstructuredText;
                }
            }
            Some(e)
        }
        Value::Bool(true) => Some(e),
        Value::Number(n) => {
            if n.as_f64() == Some(0.0) {
                None
            } else {
                Some(e)
            }
        }
        Value::Array(a) => (!a.is_empty()).then_some(e),
        Value::Object(m) => {
            if let Some(c) = m.get("code").and_then(parse_exact_json_i64) {
                if c >= 0 {
                    e.code = c;
                }
            }
            match m.get("status") {
                Some(Value::String(s)) => {
                    e.raw_status = s.clone();
                    e.status = s.trim().to_string();
                }
                Some(Value::Number(n)) => {
                    e.status = n.to_string();
                    e.status_numeric = true;
                }
                _ => {}
            }
            if let Some(Value::String(s)) = m.get("message") {
                e.message = s.trim().to_string();
            }
            let has_details = matches!(m.get("details"), Some(Value::Array(a)) if !a.is_empty());
            if e.code == 0
                && e.status.is_empty()
                && e.message.is_empty()
                && !has_details
                && !info.has_error_info
                && !has_non_empty_rpc_error_fields(m)
            {
                return None;
            }
            e.apply(&info);
            if info.scope_insufficient {
                e.scope_insufficient = true;
                e.scope_kind = ScopeKind::ErrorInfo;
            } else if info.strict_reason.is_empty()
                && !info.has_error_info
                && (e.message.to_uppercase().contains(SCOPE_MARKER)
                    || e.status.to_uppercase().contains(SCOPE_MARKER))
            {
                e.scope_insufficient = true;
                e.scope_kind = ScopeKind::UnstructuredText;
            }
            Some(e)
        }
        _ => None,
    }
}

impl InBandError {
    #[allow(dead_code)] // 同上：留给流式带内错误
    pub fn is_scope_insufficient_for_status(&self, status: u16) -> bool {
        if self.has_strict_denial || !self.scope_insufficient {
            return false;
        }
        match self.scope_kind {
            ScopeKind::ErrorInfo => matches!(status, 0 | 400 | 403),
            ScopeKind::OAuthInvalidScope => matches!(status, 0 | 400),
            ScopeKind::UnstructuredText => matches!(status, 0 | 403),
            ScopeKind::None => false,
        }
    }
}

/// OAuth token 缺 aicode scope（要重新授权，不是封号）。
pub fn is_insufficient_scope(status: u16, body: &[u8]) -> bool {
    if !matches!(status, 0 | 400 | 403) {
        return false;
    }
    let t = body.trim_ascii();
    match parse_json(t) {
        Some(root) => {
            let s = summarize(t);
            if !s.strict_reason.is_empty() {
                return false;
            }
            if s.has_error_info {
                return s.scope_insufficient;
            }
            let obj = match &root {
                Value::Array(a) => a.first().unwrap_or(&Value::Null),
                v => v,
            };
            if matches!(status, 0 | 400) {
                if let Some(Value::String(e)) = obj.get("error") {
                    if e == "invalid_scope" {
                        return true;
                    }
                }
            }
            let structured = matches!(obj.get("error"), Some(Value::Object(_)))
                || matches!(get(obj, "response.error"), Some(Value::Object(_)))
                || matches!(obj.get("details"), Some(Value::Array(_)));
            if structured && matches!(status, 0 | 403) {
                return parse_in_band(t).is_some_and(|e| {
                    e.message.to_uppercase().contains(SCOPE_MARKER)
                        || e.status.to_uppercase().contains(SCOPE_MARKER)
                });
            }
            false
        }
        None => {
            matches!(status, 0 | 403)
                && String::from_utf8_lossy(t).to_uppercase().contains(SCOPE_MARKER)
        }
    }
}

/// 403 LOCATION_NOT_ELIGIBLE：返回识别到的地区（可能为空串）。
pub fn location_not_eligible(status: u16, body: &[u8]) -> Option<String> {
    if !matches!(status, 0 | 403) {
        return None;
    }
    let s = summarize(body);
    if !s.location_not_eligible {
        return None;
    }
    if status == 0 {
        let e = parse_in_band(body)?;
        let ok = e.code == 403 || e.code == 7 || e.status.eq_ignore_ascii_case("PERMISSION_DENIED");
        if !ok {
            return None;
        }
    }
    Some(s.detected_location)
}

/// 错误体里带 MODEL_CAPACITY_EXHAUSTED（模型整体没算力，不是账号问题）。
pub fn has_model_capacity_exhausted(body: &[u8]) -> bool {
    let Some(root) = parse_json(unwrap_rpc(body).trim_ascii()) else {
        return false;
    };
    ["error.details", "response.error.details"].iter().any(|p| {
        details_at(&root, p)
            .iter()
            .any(|d| gstr_at(d, "reason").trim().eq_ignore_ascii_case("MODEL_CAPACITY_EXHAUSTED"))
    })
}

// ---------------------------------------------------------------------------
// 重试延迟解析（json_retry_helpers.go 逐行移植）
// ---------------------------------------------------------------------------

const MAX_NANOS: u64 = 1 << 63;

/// Go `time.ParseDuration` 的忠实移植，返回纳秒（可为负）。
fn go_parse_duration(orig: &str) -> Option<i64> {
    let mut s = orig.as_bytes();
    let mut neg = false;
    if let Some(&c) = s.first() {
        if c == b'-' || c == b'+' {
            neg = c == b'-';
            s = &s[1..];
        }
    }
    if s == b"0" {
        return Some(0);
    }
    if s.is_empty() {
        return None;
    }
    let mut d: u64 = 0;
    while !s.is_empty() {
        let c = s[0];
        if !(c == b'.' || c.is_ascii_digit()) {
            return None;
        }
        // leadingInt
        let pl = s.len();
        let mut v: u64 = 0;
        let mut i = 0;
        while i < s.len() && s[i].is_ascii_digit() {
            if v > MAX_NANOS / 10 {
                return None;
            }
            v = v * 10 + u64::from(s[i] - b'0');
            if v > MAX_NANOS {
                return None;
            }
            i += 1;
        }
        s = &s[i..];
        let pre = pl != s.len();
        // leadingFraction
        let mut f: u64 = 0;
        let mut scale: f64 = 1.0;
        let mut post = false;
        if s.first() == Some(&b'.') {
            s = &s[1..];
            let pl = s.len();
            let mut overflow = false;
            let mut i = 0;
            while i < s.len() && s[i].is_ascii_digit() {
                if !overflow {
                    if f > (MAX_NANOS - 1) / 10 {
                        overflow = true;
                    } else {
                        let y = f * 10 + u64::from(s[i] - b'0');
                        if y > MAX_NANOS {
                            overflow = true;
                        } else {
                            f = y;
                            scale *= 10.0;
                        }
                    }
                }
                i += 1;
            }
            s = &s[i..];
            post = pl != s.len();
        }
        if !pre && !post {
            return None;
        }
        let mut i = 0;
        while i < s.len() {
            let c = s[i];
            if c == b'.' || c.is_ascii_digit() {
                break;
            }
            i += 1;
        }
        if i == 0 {
            return None;
        }
        let unit: u64 = match &s[..i] {
            b"ns" => 1,
            // "µs"（U+00B5）与 "μs"（U+03BC）
            b"us" | b"\xc2\xb5s" | b"\xce\xbcs" => 1_000,
            b"ms" => 1_000_000,
            b"s" => 1_000_000_000,
            b"m" => 60 * 1_000_000_000,
            b"h" => 3600 * 1_000_000_000,
            _ => return None,
        };
        s = &s[i..];
        if v > MAX_NANOS / unit {
            return None;
        }
        v *= unit;
        if f > 0 {
            let add = (f as f64) * (unit as f64 / scale);
            // Go: uint64(float64) 对超大值是实现定义的；这里饱和后由溢出检查拦下
            v = v.saturating_add(if add >= 1.8446744073709552e19 { u64::MAX } else { add as u64 });
            if v > MAX_NANOS {
                return None;
            }
        }
        d = d.checked_add(v)?;
        if d > MAX_NANOS {
            return None;
        }
    }
    if neg {
        // d ≤ 1<<63，取负安全
        return Some((d as i128).wrapping_neg() as i64);
    }
    if d > MAX_NANOS - 1 {
        return None;
    }
    Some(d as i64)
}

fn parse_lower_duration(raw: &str) -> Option<i64> {
    go_parse_duration(&raw.to_lowercase())
}

fn valid_retry(ns: i64, allow_zero: bool) -> bool {
    if allow_zero { ns >= 0 } else { ns > 0 }
}

fn nanos(ns: i64) -> Duration {
    Duration::from_nanos(ns.max(0) as u64)
}

fn re_message_retry() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        // Go RE2：\b 为 ASCII 词边界、\s 为 [\t\n\f\r ]、\d 为 ASCII 数字
        Regex::new(
            r"(?i)(?-u:\b)(?:after|retry[\t\n\f\r ]+in)[\t\n\f\r ]+([0-9]+(?:\.[0-9]+)?(?:h|ms|m|s)(?:[0-9]+(?:\.[0-9]+)?(?:ms|m|s))*)(?-u:\b)",
        )
        .expect("retry message regex")
    })
}

fn re_partial_retry_field() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#""(?:retryDelay|retry_delay|quotaResetDelay|quota_reset_delay)"[\t\n\f\r ]*:[\t\n\f\r ]*"([^"\\]+)""#,
        )
        .expect("partial retry regex")
    })
}

fn parse_structured_field(detail: &Value, allow_zero: bool, paths: &[&str]) -> Option<i64> {
    for p in paths {
        let raw = gstr_at(detail, p);
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        if let Some(d) = parse_lower_duration(raw) {
            if valid_retry(d, allow_zero) {
                return Some(d);
            }
        }
    }
    None
}

fn first_details(v: &Value) -> Option<&Vec<Value>> {
    for p in [
        "error.details",
        "0.error.details",
        "response.error.details",
        "0.response.error.details",
    ] {
        if let Some(Value::Array(a)) = get(v, p) {
            return Some(a);
        }
    }
    None
}

fn parse_structured_retry_delay(body: &[u8], allow_zero: bool) -> Option<i64> {
    if body.is_empty() {
        return None;
    }
    let v = parse_json(body)?;
    let items = first_details(&v)?;
    for d in items {
        if gstr(get(d, "@type")) != RETRY_INFO {
            continue;
        }
        if let Some(x) = parse_structured_field(d, allow_zero, &["retryDelay", "retry_delay"]) {
            return Some(x);
        }
    }
    for d in items {
        if gstr(get(d, "@type")) != ERROR_INFO {
            continue;
        }
        if let Some(x) = parse_structured_field(
            d,
            allow_zero,
            &["metadata.quotaResetDelay", "metadata.quota_reset_delay"],
        ) {
            return Some(x);
        }
    }
    None
}

fn parse_message_retry_delay(body: &[u8], allow_zero: bool) -> Option<i64> {
    if body.is_empty() {
        return None;
    }
    let v = parse_json(body)?;
    let mut message = String::new();
    for p in [
        "error.message",
        "0.error.message",
        "response.error.message",
        "0.response.error.message",
    ] {
        let c = gstr_at(&v, p);
        let c = c.trim();
        if !c.is_empty() {
            message = c.to_string();
            break;
        }
    }
    if message.is_empty() {
        return None;
    }
    for caps in re_message_retry().captures_iter(&message) {
        let Some(m) = caps.get(1) else { continue };
        if m.as_str().is_empty() {
            continue;
        }
        if let Some(d) = parse_lower_duration(m.as_str()) {
            if valid_retry(d, allow_zero) {
                return Some(d);
            }
        }
    }
    None
}

/// 取第一个非空（trim 后）的头值；HeaderMap 键本身大小写不敏感。
fn header_value(headers: &HeaderMap, name: &str) -> String {
    for v in headers.get_all(name) {
        if let Ok(s) = v.to_str() {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    String::new()
}

fn parse_retry_after_header(headers: Option<&HeaderMap>, now: SystemTime, allow_zero: bool) -> Option<i64> {
    let headers = headers?;
    let raw_ms = header_value(headers, "retry-after-ms");
    if !raw_ms.is_empty() {
        if let Ok(ms) = raw_ms.parse::<i64>() {
            if ms > 0 || (allow_zero && ms == 0) {
                if ms > i64::MAX / 1_000_000 {
                    return Some(i64::MAX);
                }
                return Some(ms * 1_000_000);
            }
        }
    }
    let raw = header_value(headers, "retry-after");
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<i64>() {
        if secs < 0 || (!allow_zero && secs == 0) {
            return None;
        }
        if secs > i64::MAX / 1_000_000_000 {
            return Some(i64::MAX);
        }
        return Some(secs * 1_000_000_000);
    }
    if let Ok(deadline) = httpdate::parse_http_date(&raw) {
        if let Ok(d) = deadline.duration_since(now) {
            if !d.is_zero() {
                return Some(i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
            }
        }
    }
    None
}

/// `ParseRetryDelay`：结构化 RetryInfo/ErrorInfo，再看 message；保留显式 0。
pub fn parse_retry_delay(body: &[u8]) -> Option<Duration> {
    parse_structured_retry_delay(body, true)
        .or_else(|| parse_message_retry_delay(body, true))
        .map(nanos)
}

/// `ParseRetryDelayWithHeaders`：body 没有提示时回落到 retry-after-ms / Retry-After。
pub fn parse_retry_delay_with_headers(
    headers: Option<&HeaderMap>,
    body: &[u8],
    now: SystemTime,
) -> Option<Duration> {
    parse_retry_delay(body).or_else(|| parse_retry_after_header(headers, now, true).map(nanos))
}

/// `MaxRetryDelayWithHeaders`：所有信号取最大值，不在较短提示处短路。
pub fn max_retry_delay(headers: Option<&HeaderMap>, body: &[u8], now: SystemTime) -> Option<Duration> {
    let mut max: Option<i64> = None;
    let mut observe = |d: i64| {
        if d < 0 {
            return;
        }
        if max.is_none_or(|m| d > m) {
            max = Some(d);
        }
    };
    let u = unwrap_rpc(body);
    if !u.is_empty() {
        if let Some(v) = parse_json(u) {
            for path in ["error.details", "response.error.details"] {
                for d in details_at(&v, path) {
                    match type_trimmed(d).as_str() {
                        RETRY_INFO => {
                            if let Some(x) = parse_structured_field(d, true, &["retryDelay", "retry_delay"]) {
                                observe(x);
                            }
                        }
                        ERROR_INFO => {
                            if let Some(x) = parse_structured_field(
                                d,
                                true,
                                &["metadata.quotaResetDelay", "metadata.quota_reset_delay"],
                            ) {
                                observe(x);
                            }
                        }
                        _ => {}
                    }
                }
            }
            for path in ["error.message", "response.error.message"] {
                let msg = gstr_at(&v, path);
                let msg = msg.trim();
                if msg.is_empty() {
                    continue;
                }
                for caps in re_message_retry().captures_iter(msg) {
                    if let Some(m) = caps.get(1).filter(|m| !m.as_str().is_empty()) {
                        if let Some(x) = parse_lower_duration(m.as_str()) {
                            observe(x);
                        }
                    }
                }
            }
        } else {
            let raw = String::from_utf8_lossy(u);
            for caps in re_partial_retry_field().captures_iter(&raw) {
                let (Some(whole), Some(val)) = (caps.get(0), caps.get(1)) else { continue };
                if whole.start() > 0 && raw.as_bytes()[whole.start() - 1] == b'\\' {
                    continue;
                }
                let s = val.as_str().trim();
                if s.is_empty() {
                    continue;
                }
                if let Some(x) = parse_lower_duration(s) {
                    observe(x);
                }
            }
            for caps in re_message_retry().captures_iter(&raw) {
                if let Some(m) = caps.get(1).filter(|m| !m.as_str().is_empty()) {
                    if let Some(x) = parse_lower_duration(m.as_str()) {
                        observe(x);
                    }
                }
            }
        }
    }
    if let Some(h) = parse_retry_after_header(headers, now, true) {
        observe(h);
    }
    max.map(nanos)
}

fn is_json_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

fn is_retry_delay_key(key: &[u8]) -> bool {
    matches!(key, b"retryDelay" | b"retry_delay" | b"quotaResetDelay" | b"quota_reset_delay")
}

/// 截断/非法 JSON 里是否有 retryDelay 类键的值在 EOF 前无法完整解析。
fn has_truncated_retry_delay_key(raw: &[u8]) -> bool {
    let mut end = raw.len();
    while end > 0 && is_json_ws(raw[end - 1]) {
        end -= 1;
    }
    let t = &raw[..end];
    let mut stack: Vec<u8> = Vec::new();
    let mut last: u8 = 0;
    let mut i = 0usize;
    while i < t.len() {
        let c = t[i];
        match c {
            b' ' | b'\t' | b'\r' | b'\n' => {}
            b'{' | b'[' => {
                stack.push(c);
                last = c;
            }
            b'}' => {
                if stack.last() != Some(&b'{') {
                    return false;
                }
                stack.pop();
                last = c;
            }
            b']' => {
                if stack.last() != Some(&b'[') {
                    return false;
                }
                stack.pop();
                last = c;
            }
            b'"' => {
                let is_key_pos = stack.last() == Some(&b'{') && (last == b'{' || last == b',');
                let str_start = i + 1;
                let mut escaped = false;
                let mut closed = false;
                i += 1;
                while i < t.len() {
                    if escaped {
                        escaped = false;
                    } else if t[i] == b'\\' {
                        escaped = true;
                    } else if t[i] == b'"' {
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return is_key_pos && is_retry_delay_key(&t[str_start..]);
                }
                let key = &t[str_start..i];
                last = b'"';
                if !is_key_pos || !is_retry_delay_key(key) {
                    i += 1;
                    continue;
                }
                let mut j = i + 1;
                while j < t.len() && is_json_ws(t[j]) {
                    j += 1;
                }
                if j >= t.len() {
                    return true;
                }
                if t[j] != b':' {
                    // Go: i = j-1，随后 for 的 i++ 落到 j
                    i = j;
                    continue;
                }
                j += 1;
                while j < t.len() && is_json_ws(t[j]) {
                    j += 1;
                }
                if j >= t.len() {
                    return true;
                }
                if t[j] == b'"' {
                    let val_start = j + 1;
                    let mut esc = false;
                    let mut vclosed = false;
                    j += 1;
                    while j < t.len() {
                        if esc {
                            esc = false;
                        } else if t[j] == b'\\' {
                            esc = true;
                        } else if t[j] == b'"' {
                            vclosed = true;
                            break;
                        }
                        j += 1;
                    }
                    if !vclosed {
                        return true;
                    }
                    let content = String::from_utf8_lossy(&t[val_start..j]);
                    let content = content.trim();
                    if !content.is_empty() && parse_lower_duration(content).is_none() {
                        return true;
                    }
                    i = j + 1;
                    last = b'"';
                    continue;
                }
                if t[j..].starts_with(b"null") {
                    let e = j + 4;
                    if e == t.len() || matches!(t[e], b',' | b'}' | b']') || is_json_ws(t[e]) {
                        i = e;
                        last = b'l';
                        continue;
                    }
                }
                return true;
            }
            _ => last = c,
        }
        i += 1;
    }
    false
}

/// `ExceedsAntigravityRetryDelayLimit`。
pub fn exceeds_limit(headers: Option<&HeaderMap>, body: &[u8], now: SystemTime, limit: Duration) -> bool {
    if max_retry_delay(headers, body, now).is_some_and(|m| m > limit) {
        return true;
    }
    let u = unwrap_rpc(body);
    !u.is_empty() && parse_json(u).is_none() && has_truncated_retry_delay_key(u)
}

pub fn exceeds_ceiling(headers: Option<&HeaderMap>, body: &[u8], now: SystemTime) -> bool {
    exceeds_limit(headers, body, now, CEILING)
}

/// 超过 240s 天花板时给出的冷却：实际最大值，或保守的 241s。
pub fn ceiling_retry_after(headers: Option<&HeaderMap>, body: &[u8], now: SystemTime) -> Option<Duration> {
    if !exceeds_ceiling(headers, body, now) {
        return None;
    }
    if let Some(m) = max_retry_delay(headers, body, now).filter(|m| *m > CEILING) {
        return Some(m);
    }
    Some(CEILING + Duration::from_secs(1))
}

// ---------------------------------------------------------------------------
// 429 判定 / 同账号微重试
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind429 {
    /// 无明确信号：软限流（换号重试，不长时冷却）
    Soft,
    /// 同账号短暂等待后立刻重试
    Instant,
    /// 短冷却、换号
    ShortCooldown,
    /// 配额耗尽
    FullQuota,
    /// 结构化策略拒绝
    PolicyDenied,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision429 {
    pub kind: Kind429,
    pub retry_after: Option<Duration>,
    pub reason: String,
}

/// `decideAntigravity429WithHeaders` 逐行移植。
pub fn decide_429(body: &[u8], headers: Option<&HeaderMap>, now: SystemTime) -> Decision429 {
    let mut dec = Decision429 { kind: Kind429::Soft, retry_after: None, reason: String::new() };
    let u = unwrap_rpc(body);
    dec.retry_after = ceiling_retry_after(headers, u, now)
        .or_else(|| parse_retry_delay_with_headers(headers, u, now));
    if u.is_empty() {
        return dec;
    }
    let v = parse_json(u);
    let at = |p: &str| v.as_ref().map(|v| gstr_at(v, p)).unwrap_or_default();
    let mut status = at("error.status").trim().to_string();
    if status.is_empty() {
        status = at("response.error.status").trim().to_string();
    }
    let mut is_re = status.eq_ignore_ascii_case("RESOURCE_EXHAUSTED");
    let mut is_unav = status.eq_ignore_ascii_case("UNAVAILABLE");
    if !is_re && !is_unav && status.is_empty() {
        if let Some(v) = v.as_ref() {
            for p in ["error.code", "response.error.code"] {
                if let Some(cv) = get(v, p) {
                    if let Some(code) = parse_exact_json_i64(cv) {
                        match code {
                            8 => is_re = true,
                            14 => is_unav = true,
                            _ => {}
                        }
                        break;
                    }
                }
            }
        }
    }
    let allow_re = is_re || (status.is_empty() && !is_unav);

    let policy = parse_policy_error(body);
    if !policy.reason.is_empty() {
        dec.kind = if is_hard_billing_reason(&policy.reason) {
            Kind429::FullQuota
        } else {
            Kind429::PolicyDenied
        };
        dec.reason = policy.reason;
        return dec;
    }
    if is_hard_quota_message(u) {
        dec.kind = Kind429::FullQuota;
        dec.reason = "quota_exhausted".into();
        return dec;
    }
    if !allow_re && !is_unav {
        return dec;
    }

    let within = !exceeds_ceiling(headers, u, now);
    if let Some(v) = v.as_ref() {
        for path in ["error.details", "response.error.details"] {
            for d in details_at(v, path) {
                if type_trimmed(d) != ERROR_INFO {
                    continue;
                }
                let reason = gstr(get(d, "reason")).trim().to_string();
                dec.reason = reason.clone();
                match reason.to_uppercase().as_str() {
                    "MODEL_CAPACITY_EXHAUSTED" => {
                        dec.kind = if within && dec.retry_after.is_some_and(|r| r < INSTANT) {
                            Kind429::Instant
                        } else {
                            Kind429::ShortCooldown
                        };
                        return dec;
                    }
                    "QUOTA_EXHAUSTED" | "QUOTA_ENDPOINT_EXHAUSTED" | "QUOTA_PRODUCT_EXHAUSTED"
                    | "QUOTA_RECIPE_EXHAUSTED" => {
                        if allow_re {
                            dec.kind = Kind429::FullQuota;
                            return dec;
                        }
                    }
                    "RATE_LIMIT_EXCEEDED" => {
                        if !allow_re {
                            continue;
                        }
                        let Some(ra) = dec.retry_after else {
                            dec.kind = Kind429::Soft;
                            return dec;
                        };
                        dec.kind = if within && ra < INSTANT {
                            Kind429::Instant
                        } else if ra < SHORT {
                            Kind429::ShortCooldown
                        } else {
                            Kind429::FullQuota
                        };
                        return dec;
                    }
                    _ => {}
                }
            }
        }
    }
    if !allow_re {
        return dec;
    }
    let lower = String::from_utf8_lossy(u).to_lowercase();
    for kw in QUOTA_KEYWORDS_429 {
        if *kw == "daily" {
            // 已由 is_hard_quota_message 以去主机名+词边界方式判断过
            continue;
        }
        if lower.contains(kw) {
            dec.kind = Kind429::FullQuota;
            dec.reason = "quota_exhausted".into();
            return dec;
        }
    }
    dec.kind = Kind429::Soft;
    dec
}

/// `shouldAntigravitySameAuthMicroRetry`：返回 `Some(hint)` 表示同账号重试。
/// （请求级 stop rule 未移植——asale 没有该配置。）
pub fn same_auth_micro_retry(
    status: u16,
    headers: Option<&HeaderMap>,
    body: &[u8],
    now: SystemTime,
) -> Option<Option<Duration>> {
    if status == 402 {
        return None;
    }
    if parse_policy_error(body).is_terminal() {
        return None;
    }
    if has_hard_billing_reason(body) {
        return None;
    }
    if status == 429 && is_hard_quota_message(body) {
        return None;
    }
    if exceeds_ceiling(headers, body, now) {
        return None;
    }
    match status {
        429 | 500 | 502 | 503 => {
            if is_tpu_retryable(body) {
                return Some(None);
            }
            if status != 429 && is_plain_502(body) {
                return Some(None);
            }
        }
        400 => {
            if is_incomplete_envelope_eof(status, body) {
                return Some(None);
            }
        }
        _ => {}
    }
    if status == 429 {
        let d = decide_429(body, headers, now);
        if d.kind == Kind429::Instant {
            return Some(d.retry_after);
        }
    }
    None
}

/// `AntigravityTPURetryBackoff`：100ms/200ms/400ms，上游给了更小的提示就用提示。
pub fn backoff(attempt: u32, hint: Option<Duration>) -> Duration {
    let base = Duration::from_millis(100)
        .checked_mul(1u32.checked_shl(attempt).unwrap_or(u32::MAX))
        .unwrap_or(Duration::MAX);
    match hint {
        Some(h) if h < base => h,
        _ => base,
    }
}

/// `antigravityReadErrorRetryBlocked`：错误体读失败时，已读到的部分是否禁止重试。
pub fn read_error_retry_blocked(status: u16, headers: Option<&HeaderMap>, partial: &[u8], now: SystemTime) -> bool {
    if status == 402 || status == 403 {
        return true;
    }
    let non2xx = !(200..300).contains(&status);
    if non2xx && exceeds_ceiling(headers, partial, now) {
        return true;
    }
    if non2xx && parse_policy_error(partial).is_terminal() {
        return true;
    }
    status == 429 && is_hard_quota_message(partial)
}

/// 零输出且以畸形工具调用结束：按可重试 502 处理。
pub fn is_zero_output_malformed(finish_reason: &str, has_visible_parts: bool) -> bool {
    !has_visible_parts
        && matches!(
            finish_reason.trim().to_ascii_uppercase().as_str(),
            "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" | "MALFORMED_RESPONSE"
        )
}

/// gjson `Result.Int()`：数字截断取整，字符串先按整数、再按浮点解析。
fn gjson_int(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().map(|f| f as i64).unwrap_or(0)),
        Some(Value::String(s)) => s
            .parse::<i64>()
            .ok()
            .or_else(|| s.parse::<f64>().ok().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::Bool(true)) => 1,
        _ => 0,
    }
}

/// gjson `Result.Bool()`。
fn gjson_bool(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(s.as_str(), "1" | "t" | "T" | "true" | "TRUE" | "True"),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        _ => false,
    }
}

/// 执行器对 2xx 响应体的带内错误判定（`extractAntigravityInBandError` +
/// `antigravityInBandErrorStatusCode`）：入参应是 `unwrap_rpc` 之后的字节。
/// 有错误时返回映射后的 HTTP 状态码。
///
/// 注意比 [`parse_in_band`] 窄：只认 `error`（非 null）或对象形态的 `response.error`，
/// 不看顶层 `details`——与上游执行器保持一致，避免把正常响应误判成错误。
pub fn executor_in_band_status(unwrapped: &[u8]) -> Option<u16> {
    let v = parse_json(unwrapped.trim_ascii())?;
    let err = match v.get("error") {
        Some(e) if !e.is_null() => e,
        _ => match get(&v, "response.error") {
            Some(e @ Value::Object(_)) => e,
            _ => return None,
        },
    };
    let code = gjson_int(err.get("code"));
    let status = gstr(err.get("status"));
    Some(map_rpc_status(code, &status))
}

fn part_obj<'a>(part: &'a Value, a: &str, b: &str) -> [Option<&'a Value>; 2] {
    [part.get(a), part.get(b)]
}

fn non_blank(v: Option<&Value>) -> bool {
    !gstr(v).trim().is_empty()
}

fn valid_function_call(fc: Option<&Value>) -> bool {
    let Some(fc @ Value::Object(_)) = fc else { return false };
    if non_blank(fc.get("name")) || non_blank(fc.get("id")) {
        return true;
    }
    for k in ["partialArgs", "partial_args"] {
        if matches!(fc.get(k), Some(Value::Array(a)) if !a.is_empty()) {
            return true;
        }
    }
    matches!(fc.get("args"), Some(Value::Object(m)) if !m.is_empty())
}

fn obj(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| v.is_object())
}

fn part_has_media_or_tool(part: &Value) -> bool {
    part_obj(part, "functionCall", "function_call").into_iter().any(valid_function_call)
        || part_obj(part, "inlineData", "inline_data")
            .into_iter()
            .any(|d| obj(d).is_some_and(|d| non_blank(d.get("data"))))
        || part_obj(part, "fileData", "file_data")
            .into_iter()
            .any(|d| obj(d).is_some_and(|d| non_blank(d.get("fileUri")) || non_blank(d.get("file_uri"))))
        || part_obj(part, "executableCode", "executable_code")
            .into_iter()
            .any(|d| obj(d).is_some_and(|d| non_blank(d.get("code"))))
        || part_obj(part, "codeExecutionResult", "code_execution_result")
            .into_iter()
            .any(|d| obj(d).is_some_and(|d| non_blank(d.get("output")) || non_blank(d.get("outcome"))))
        || part_obj(part, "audioTranscription", "audio_transcription").into_iter().any(|d| {
            obj(d).is_some_and(|d| matches!(d.get("text"), Some(Value::String(s)) if !s.trim().is_empty()))
        })
}

/// `CheckGeminiZeroOutputNonStream(…, allowResponseWrapper=true)`：完整的非流式响应以
/// 畸形工具调用/畸形响应结束且没有任何可见输出时，返回该 finishReason。
pub fn zero_output_finish(body: &[u8]) -> Option<String> {
    let t = body.trim_ascii();
    let t = t.strip_prefix(b"data:").map(|r| r.trim_ascii()).unwrap_or(t);
    if !t.starts_with(b"{") {
        return None;
    }
    let root = parse_json(t)?;
    let candidates = match root.get("candidates") {
        Some(c) => Some(c),
        None => get(&root, "response.candidates"),
    };
    let Some(Value::Array(cands)) = candidates else { return None };
    let mut finish = String::new();
    let mut visible = false;
    for cand in cands {
        if finish.is_empty() {
            let fr = gstr(cand.get("finishReason")).trim().to_string();
            finish = if fr.is_empty() { gstr(cand.get("finish_reason")).trim().to_string() } else { fr };
        }
        if matches!(get(cand, "groundingMetadata.groundingChunks"), Some(Value::Array(a)) if !a.is_empty()) {
            visible = true;
        }
        let Some(Value::Array(parts)) = get(cand, "content.parts") else { continue };
        for part in parts {
            if gjson_bool(part.get("thought")) {
                continue;
            }
            if part_has_media_or_tool(part) || non_blank(part.get("text")) {
                visible = true;
            }
        }
    }
    is_zero_output_malformed(&finish, visible).then(|| finish.to_ascii_uppercase())
}

// ---------------------------------------------------------------------------
// OAuth 错误体（token 交换 / 刷新）
// ---------------------------------------------------------------------------

/// 2xx token 响应体上限（Go `maxAntigravityAuthResponseBytes`）。
pub const MAX_AUTH_RESPONSE_BYTES: usize = 1 << 20;
/// 非 2xx 错误体上限（Go `maxAntigravityAuthErrorBodyBytes`）。
pub const MAX_AUTH_ERROR_BODY_BYTES: usize = 64 << 10;
/// 格式化后错误消息上限（Go `maxAntigravityAuthErrorMessageBytes`）。
pub const MAX_AUTH_ERROR_MESSAGE_BYTES: usize = 8 << 10;
/// 刷新得到的 expires_in 上限（Go `antigravityAICodeMaxExpiresInSeconds`）。
pub const MAX_EXPIRES_IN_SECS: i64 = 86_400;

const MAX_CODE_SNIPPET: usize = 128;
const MAX_DESC_SNIPPET: usize = 512;
const MAX_FALLBACK_SNIPPET: usize = 256;
const MAX_RPC_STATUS_SNIPPET: usize = 64;
const MAX_RPC_MESSAGE_SNIPPET: usize = 256;

/// 按 UTF-8 字符边界截到不超过 `max` 字节。
pub fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn snippet(s: &str, max: usize) -> String {
    if s.len() > max {
        format!("{}...", truncate_utf8(s, max - 3))
    } else {
        s.to_string()
    }
}

/// 抹掉裸露的 Google access/refresh token、sk- key 与 plt= 申诉令牌
/// （Go `util.RedactCredentialSecrets`）。
pub fn redact_secrets(s: &str) -> String {
    static RES: OnceLock<[Regex; 4]> = OnceLock::new();
    if s.is_empty() {
        return String::new();
    }
    let [plt, access, refresh, key] = RES.get_or_init(|| {
        [
            Regex::new(r#"(?i)(^|[?&\s"'(=,:;\[]|\\u0026|\\u003f)plt=(?:\[redacted\]|[^\s&"'<>\\,;)}\]])+"#).unwrap(),
            Regex::new(r"\bya29\.[A-Za-z0-9._-]+").unwrap(),
            Regex::new(r"\b1//[A-Za-z0-9._-]+").unwrap(),
            Regex::new(r"\bsk-[A-Za-z0-9._-]{16,}").unwrap(),
        ]
    });
    let s = plt.replace_all(s, "${1}plt=[REDACTED]");
    let s = access.replace_all(&s, "[REDACTED]");
    let s = refresh.replace_all(&s, "[REDACTED]");
    key.replace_all(&s, "[REDACTED]").into_owned()
}

impl InBandError {
    /// Go `GoogleInBandRPCError.Summary`。
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.code != 0 {
            parts.push(format!("code={}", self.code));
        }
        let mut status = String::new();
        if !self.status_numeric {
            status = truncate_utf8(redact_secrets(&self.status).trim(), MAX_RPC_STATUS_SNIPPET).to_string();
            if !status.is_empty() {
                parts.push(format!("status={status}"));
            }
        }
        let msg = redact_secrets(&self.message).trim().to_string();
        if !msg.is_empty() && !msg.eq_ignore_ascii_case(&status) {
            parts.push(snippet(&msg, MAX_RPC_MESSAGE_SNIPPET));
        }
        if parts.is_empty() {
            return if self.scope_insufficient {
                "reason=ACCESS_TOKEN_SCOPE_INSUFFICIENT".into()
            } else {
                "unknown RPC error".into()
            };
        }
        parts.join(", ")
    }
}

/// OAuth 错误体 → 可展示的一行（Go `FormatOAuthErrorBody`）：
/// `error: error_description` / in-band RPC 摘要 / 纯文本兜底；其它 JSON 返回空。
pub fn format_oauth_error_body(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    let trimmed = trimmed.strip_prefix('\u{feff}').unwrap_or(trimmed).trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(top) = serde_json::from_str::<Value>(trimmed) {
        if let Some(code) = top.get("error").and_then(Value::as_str).filter(|_| top.is_object()) {
            let code = snippet(redact_secrets(code).trim(), MAX_CODE_SNIPPET);
            let desc = top
                .get("error_description")
                .and_then(Value::as_str)
                .map(|d| snippet(redact_secrets(d).trim(), MAX_DESC_SNIPPET))
                .unwrap_or_default();
            return match (code.is_empty(), desc.is_empty()) {
                (false, false) if !code.eq_ignore_ascii_case(&desc) => format!("{code}: {desc}"),
                (false, _) => code,
                (true, false) => desc,
                (true, true) => String::new(),
            };
        }
        if let Some(mut rpc) = parse_in_band(trimmed.as_bytes()) {
            if rpc.status_numeric {
                rpc.status.clear();
            }
            if rpc.code != 0 || !rpc.status.is_empty() || !rpc.message.is_empty() || rpc.scope_insufficient {
                return rpc.summary();
            }
        }
        if let Some(desc) = top.get("error_description").and_then(Value::as_str).filter(|_| top.is_object()) {
            return snippet(redact_secrets(desc).trim(), MAX_DESC_SNIPPET);
        }
        return String::new();
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return String::new();
    }
    let fallback = redact_secrets(trimmed).split_whitespace().collect::<Vec<_>>().join(" ");
    snippet(&fallback, MAX_FALLBACK_SNIPPET)
}

/// refresh token 已作废（重新登录才能恢复）时返回规范化的错误码
/// （Go `ParseTerminalOAuthGrantError`）。只认 400/401/403 + `error` 为字符串的 JSON 对象。
pub fn terminal_grant_error(status: u16, body: &[u8]) -> Option<&'static str> {
    if !matches!(status, 400 | 401 | 403) {
        return None;
    }
    let top = parse_json(body)?;
    let code = top.as_object()?.get("error")?.as_str()?;
    match code.trim().to_ascii_lowercase().as_str() {
        "invalid_client" => Some("invalid_client"),
        "unauthorized_client" => Some("unauthorized_client"),
        "invalid_rapt" => Some("invalid_rapt"),
        "token_revoked" => Some("token_revoked"),
        "refresh_token_revoked" => Some("refresh_token_revoked"),
        "refresh_token_expired" => Some("refresh_token_expired"),
        "invalid_grant" => {
            if top.get("error_subtype").and_then(Value::as_str).is_some_and(|s| s.trim().eq_ignore_ascii_case("invalid_rapt")) {
                return Some("invalid_rapt");
            }
            let desc = top.get("error_description").and_then(Value::as_str)?.trim().to_ascii_lowercase();
            matches!(
                desc.strip_suffix('.').unwrap_or(&desc),
                "token has been expired or revoked" | "refresh token expired" | "refresh token revoked" | "refresh token has been revoked"
            )
            .then_some("invalid_grant")
        }
        _ => None,
    }
}

/// refresh token 被吊销/过期这类必须重新登录的错误；发布器据此把账号的通道全部按 auth 暂停。
#[derive(Debug)]
pub struct TerminalGrant {
    pub code: &'static str,
    pub detail: String,
}

impl std::fmt::Display for TerminalGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "antigravity refresh token is no longer valid ({}); sign in again", self.code)?;
        if !self.detail.is_empty() && self.detail != self.code {
            write!(f, ": {}", self.detail)?;
        }
        Ok(())
    }
}

impl std::error::Error for TerminalGrant {}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderName, HeaderValue};

    fn hdr(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_795_000_000)
    }

    const S: u64 = 1_000_000_000;

    #[test]
    fn go_duration_parity() {
        assert_eq!(go_parse_duration("0"), Some(0));
        assert_eq!(go_parse_duration("-0"), Some(0));
        assert_eq!(go_parse_duration(""), None);
        assert_eq!(go_parse_duration("5"), None);
        assert_eq!(go_parse_duration("s"), None);
        assert_eq!(go_parse_duration(".s"), None);
        assert_eq!(go_parse_duration("1.5s"), Some(1_500_000_000));
        assert_eq!(go_parse_duration(".5s"), Some(500_000_000));
        assert_eq!(go_parse_duration("5.s"), Some(5_000_000_000));
        assert_eq!(go_parse_duration("1h2m3s"), Some(3_723_000_000_000));
        assert_eq!(go_parse_duration("-5s"), Some(-5_000_000_000));
        assert_eq!(go_parse_duration("+5s"), Some(5_000_000_000));
        assert_eq!(go_parse_duration("10µs"), Some(10_000));
        assert_eq!(go_parse_duration("10μs"), Some(10_000));
        assert_eq!(go_parse_duration("3ns"), Some(3));
        assert_eq!(go_parse_duration("1d"), None);
        assert_eq!(go_parse_duration("2562047h"), Some(2_562_047 * 3600 * 1_000_000_000));
        assert_eq!(go_parse_duration("2562048h"), None);
        assert_eq!(go_parse_duration("9223372036854775807ns"), Some(i64::MAX));
        assert_eq!(go_parse_duration("9223372036854775808ns"), None);
        assert_eq!(go_parse_duration("-9223372036854775808ns"), Some(i64::MIN));
        assert_eq!(go_parse_duration("36m41.110635822s"), Some(36 * 60 * 1_000_000_000 + 41_110_635_822));
    }

    #[test]
    fn parse_retry_delay_formats() {
        let ok: &[(&str, Duration)] = &[
            (
                r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"2190s"}]}}"#,
                Duration::from_secs(2190),
            ),
            (
                r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Resource has been exhausted. Please retry in 36m41.110635822s."}}"#,
                Duration::from_nanos(36 * 60 * S + 41_110_635_822),
            ),
            (
                r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded after multiple requests. Please retry in 36m41.110635822s."}}"#,
                Duration::from_nanos(36 * 60 * S + 41_110_635_822),
            ),
            (
                r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Quota will reset after 1H2M3S."}}"#,
                Duration::from_secs(3723),
            ),
            (
                r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Please retry in 36M41.5S."}}"#,
                Duration::from_millis(36 * 60_000 + 41_500),
            ),
            (
                r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"2190s"}]}}]"#,
                Duration::from_secs(2190),
            ),
            (
                r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"not-a-duration"},{"@type":"type.googleapis.com/google.rpc.ErrorInfo","metadata":{"quotaResetDelay":"120s"}}]}}"#,
                Duration::from_secs(120),
            ),
            (
                r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"0s"}]}}"#,
                Duration::ZERO,
            ),
            (
                r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","metadata":{"quota_reset_delay":"0s"}}]}}"#,
                Duration::ZERO,
            ),
            (r#"{"error":{"message":"Your quota will reset after 0s."}}"#, Duration::ZERO),
            (
                r#"{"response":{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retry_delay":"7s"}]}}}"#,
                Duration::from_secs(7),
            ),
        ];
        for (body, want) in ok {
            assert_eq!(parse_retry_delay(body.as_bytes()), Some(*want), "{body}");
        }
        for body in [
            r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"-5s"}]}}"#,
            r#"{"error":{"message":"Failed after 3models or retry in 2steps."}}"#,
            // @type 不 trim（与 Go 一致）
            r#"{"error":{"details":[{"@type":" type.googleapis.com/google.rpc.RetryInfo","retryDelay":"5s"}]}}"#,
        ] {
            assert_eq!(parse_retry_delay(body.as_bytes()), None, "{body}");
        }
    }

    #[test]
    fn retry_delay_with_headers_precedence() {
        let n = now();
        let ri = |d: &str| {
            format!(r#"{{"error":{{"code":429,"details":[{{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"{d}"}}]}}}}"#)
        };
        let h45 = hdr(&[("retry-after", "45")]);
        assert_eq!(parse_retry_delay_with_headers(Some(&h45), ri("12s").as_bytes(), n), Some(Duration::from_secs(12)));
        assert_eq!(parse_retry_delay_with_headers(Some(&h45), ri("0s").as_bytes(), n), Some(Duration::ZERO));
        let plain = br#"{"error":{"code":429}}"#;
        assert_eq!(parse_retry_delay_with_headers(Some(&h45), plain, n), Some(Duration::from_secs(45)));
        assert_eq!(parse_retry_delay_with_headers(Some(&h45), b"", n), Some(Duration::from_secs(45)));
        let future = httpdate::fmt_http_date(n + Duration::from_secs(45));
        assert_eq!(
            parse_retry_delay_with_headers(Some(&hdr(&[("retry-after", &future)])), plain, n),
            Some(Duration::from_secs(45))
        );
        let past = httpdate::fmt_http_date(n - Duration::from_secs(15));
        assert_eq!(parse_retry_delay_with_headers(Some(&hdr(&[("retry-after", &past)])), plain, n), None);
        assert_eq!(
            parse_retry_delay_with_headers(Some(&hdr(&[("retry-after", "18446744074")])), plain, n),
            Some(Duration::from_nanos(i64::MAX as u64))
        );
        assert_eq!(
            parse_retry_delay_with_headers(Some(&hdr(&[("retry-after", "0")])), plain, n),
            Some(Duration::ZERO)
        );
        for bad in ["-10", "soon"] {
            assert_eq!(parse_retry_delay_with_headers(Some(&hdr(&[("retry-after", bad)])), plain, n), None);
        }
        assert_eq!(parse_retry_delay_with_headers(None, plain, n), None);
        // retry-after-ms 优先
        let h = hdr(&[("retry-after-ms", "1500"), ("retry-after", "10")]);
        assert_eq!(parse_retry_delay_with_headers(Some(&h), b"", n), Some(Duration::from_millis(1500)));
        let h = hdr(&[("retry-after-ms", "0"), ("retry-after", "5")]);
        assert_eq!(parse_retry_after_header(Some(&h), n, true), Some(0));
        assert_eq!(parse_retry_after_header(Some(&h), n, false), Some(5 * S as i64));
        for bad in ["-100", "abc", "1.5"] {
            let h = hdr(&[("retry-after-ms", bad), ("retry-after", "7")]);
            assert_eq!(parse_retry_after_header(Some(&h), n, true), Some(7 * S as i64), "{bad}");
        }
        // 第一个非空值
        let h = hdr(&[("retry-after", " "), ("retry-after", "9")]);
        assert_eq!(parse_retry_after_header(Some(&h), n, true), Some(9 * S as i64));
    }

    #[test]
    fn truncated_key_at_eof() {
        let n = now();
        let cases: &[(&str, bool)] = &[
            (r#"{"error":{"details":[{"retryDelay"#, true),
            (r#"{"error":{"details":[{"quotaResetDelay"#, true),
            (r#"{"error":{"details":[{"a":1, "quotaResetDelay"#, true),
            (r#"{"error":{"details":[{"a":1,"retryDelay"#, true),
            (r#"{"error":{"details":["diagnostic","retryDelay"#, false),
            (r#"{"error":{"details":["diagnostic", "quotaResetDelay"#, false),
            (r#"{"error":{"message":"unmatched [ bracket","retryDelay"#, true),
            ("{\"error\":{\"details\":[{\"a\":1,\n  \"retryDelay", true),
            (r#"{"error":{"message":"retryDelay"#, false),
            (r#"{"error":{"message":"quotaResetDelay"#, false),
            ("{\"error\":{\"details\":[{\"retryDelay  \n", true),
            ("{\"error\":{\"details\":[{\"quotaResetDelay \r\n", true),
            (r#"{"error":{"message":"debug \"retryDelay"#, false),
            (r#"{"error":{"details":[{"retryDelayExtra":"2s""#, false),
            (r#"{"error":{"details":[{"retryDelay":null,"quotaResetDelay":"999"#, true),
            (r#"{"error":{"details":[{"retryDelay":"2s","quotaResetDelay":null,"other":"trunc"#, false),
            (r#"{"error":{"details":[{"retryDelay":"#, true),
            (r#"{"error":{"details":[{"retryDelay":"bogus","x":"#, true),
            (r#"{"error":{"details":[{"retryDelay":12"#, true),
        ];
        for (raw, want) in cases {
            assert_eq!(exceeds_ceiling(None, raw.as_bytes(), n), *want, "{raw}");
        }
        let mut prefix = String::from(r#"{"error":{"details":["#);
        for _ in 0..20000 {
            prefix.push_str(r#"{"retryDelay":"2s"},"#);
        }
        assert!(!has_truncated_retry_delay_key(format!(r#"{prefix}{{"other":"trunc"#).as_bytes()));
        assert!(has_truncated_retry_delay_key(format!(r#"{prefix}{{"quotaResetDelay":"999"#).as_bytes()));
        assert!(has_truncated_retry_delay_key(format!(r#"{prefix}{{"retryDelay"#).as_bytes()));
    }

    #[test]
    fn max_delay_takes_largest_signal() {
        let n = now();
        let body = br#"{"error":{"message":"retry in 2s, or after 9s","details":[
            {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"1s"},
            {"@type":" type.googleapis.com/google.rpc.ErrorInfo ","metadata":{"quotaResetDelay":"5s"}}]}}"#;
        assert_eq!(max_retry_delay(None, body, n), Some(Duration::from_secs(9)));
        let h = hdr(&[("retry-after", "30")]);
        assert_eq!(max_retry_delay(Some(&h), body, n), Some(Duration::from_secs(30)));
        // 非法 JSON：部分字段 + 消息
        let partial = br#"{"error":{"details":[{"retryDelay": "300s"},{"x":"\"retryDelay\":\"999s\"""#;
        assert_eq!(max_retry_delay(None, partial, n), Some(Duration::from_secs(300)));
        assert!(exceeds_ceiling(None, partial, n));
        assert_eq!(ceiling_retry_after(None, partial, n), Some(Duration::from_secs(300)));
        assert_eq!(ceiling_retry_after(None, br#"{"retryDelay"#, n), Some(CEILING + Duration::from_secs(1)));
        assert_eq!(ceiling_retry_after(None, body, n), None);
    }

    fn info(reason: &str) -> String {
        format!(r#"{{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"{reason}","domain":"cloudcode-pa.googleapis.com"}}"#)
    }

    fn retry(d: &str) -> String {
        format!(r#"{{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"{d}"}}"#)
    }

    fn body429(status: &str, details: &[String]) -> Vec<u8> {
        format!(
            r#"{{"error":{{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"{status}","details":[{}]}}}}"#,
            details.join(",")
        )
        .into_bytes()
    }

    #[test]
    fn decide_429_matrix() {
        let n = now();
        let k = |b: &[u8]| decide_429(b, None, n).kind;
        assert_eq!(k(&body429("RESOURCE_EXHAUSTED", &[info("MODEL_CAPACITY_EXHAUSTED"), retry("1s")])), Kind429::Instant);
        assert_eq!(k(&body429("RESOURCE_EXHAUSTED", &[info("MODEL_CAPACITY_EXHAUSTED")])), Kind429::ShortCooldown);
        assert_eq!(k(&body429("RESOURCE_EXHAUSTED", &[info("MODEL_CAPACITY_EXHAUSTED"), retry("5s")])), Kind429::ShortCooldown);
        assert_eq!(k(&body429("RESOURCE_EXHAUSTED", &[info("QUOTA_EXHAUSTED")])), Kind429::FullQuota);
        assert_eq!(k(&body429("RESOURCE_EXHAUSTED", &[info("RATE_LIMIT_EXCEEDED")])), Kind429::Soft);
        assert_eq!(k(&body429("RESOURCE_EXHAUSTED", &[info("RATE_LIMIT_EXCEEDED"), retry("0.5s")])), Kind429::Instant);
        assert_eq!(k(&body429("RESOURCE_EXHAUSTED", &[info("RATE_LIMIT_EXCEEDED"), retry("60s")])), Kind429::ShortCooldown);
        let d = decide_429(&body429("RESOURCE_EXHAUSTED", &[info("RATE_LIMIT_EXCEEDED"), retry("600s")]), None, n);
        assert_eq!(d.kind, Kind429::FullQuota);
        assert_eq!(d.retry_after, Some(Duration::from_secs(600)));
        // 超过天花板但 < 5min：不是 Instant
        assert_eq!(k(&body429("RESOURCE_EXHAUSTED", &[info("RATE_LIMIT_EXCEEDED"), retry("250s")])), Kind429::ShortCooldown);
        // UNAVAILABLE 下 QUOTA_EXHAUSTED 不算配额
        assert_eq!(k(&body429("UNAVAILABLE", &[info("QUOTA_EXHAUSTED")])), Kind429::Soft);
        assert_eq!(k(&body429("UNAVAILABLE", &[info("MODEL_CAPACITY_EXHAUSTED")])), Kind429::ShortCooldown);
        // 其它 status 直接 Soft
        assert_eq!(k(&body429("INTERNAL", &[info("QUOTA_EXHAUSTED")])), Kind429::Soft);
        // 数字 code 8 / 14
        let b8 = br#"{"error":{"code":8,"details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"QUOTA_EXHAUSTED"}]}}"#;
        assert_eq!(k(b8), Kind429::FullQuota);
        let b14 = br#"{"error":{"code":"14","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"QUOTA_EXHAUSTED"}]}}"#;
        assert_eq!(k(b14), Kind429::Soft);
        // 关键词兜底
        assert_eq!(k(br#"{"error":{"message":"Individual quota reached."}}"#), Kind429::FullQuota);
        assert_eq!(k(br#"{"error":{"message":"see daily-cloudcode-pa.googleapis.com"}}"#), Kind429::Soft);
        assert_eq!(k(br#"{"error":{"status":"UNAVAILABLE","message":"quota exhausted"}}"#), Kind429::Soft);
        assert_eq!(k(b""), Kind429::Soft);
        // 数组包裹
        let wrapped = format!("[{}]", String::from_utf8(body429("RESOURCE_EXHAUSTED", &[info("QUOTA_EXHAUSTED")])).unwrap());
        assert_eq!(k(wrapped.as_bytes()), Kind429::FullQuota);
        // 头部提示参与
        let h = hdr(&[("retry-after", "1")]);
        let d = decide_429(&body429("RESOURCE_EXHAUSTED", &[info("RATE_LIMIT_EXCEEDED")]), Some(&h), n);
        assert_eq!((d.kind, d.retry_after), (Kind429::Instant, Some(Duration::from_secs(1))));
    }

    #[test]
    fn micro_retry_rules() {
        let n = now();
        let tpu = br#"{"error":{"code":503,"message":"TPU initialization failed","status":"UNAVAILABLE"}}"#;
        if is_tpu_retryable(tpu) {
            assert_eq!(same_auth_micro_retry(503, None, tpu, n), Some(None));
            assert_eq!(same_auth_micro_retry(402, None, tpu, n), None);
        }
        let instant = body429("RESOURCE_EXHAUSTED", &[info("RATE_LIMIT_EXCEEDED"), retry("0.2s")]);
        assert_eq!(same_auth_micro_retry(429, None, &instant, n), Some(Some(Duration::from_millis(200))));
        let slow = body429("RESOURCE_EXHAUSTED", &[info("RATE_LIMIT_EXCEEDED"), retry("60s")]);
        assert_eq!(same_auth_micro_retry(429, None, &slow, n), None);
        let over = body429("RESOURCE_EXHAUSTED", &[info("MODEL_CAPACITY_EXHAUSTED"), retry("300s")]);
        assert_eq!(same_auth_micro_retry(429, None, &over, n), None);
        assert_eq!(same_auth_micro_retry(404, None, b"{}", n), None);
    }

    #[test]
    fn backoff_and_blocking() {
        assert_eq!(backoff(0, None), Duration::from_millis(100));
        assert_eq!(backoff(1, None), Duration::from_millis(200));
        assert_eq!(backoff(2, None), Duration::from_millis(400));
        assert_eq!(backoff(2, Some(Duration::from_millis(50))), Duration::from_millis(50));
        assert_eq!(backoff(0, Some(Duration::from_secs(1))), Duration::from_millis(100));
        assert_eq!(backoff(0, Some(Duration::ZERO)), Duration::ZERO);
        assert!(backoff(100, None) >= Duration::from_secs(1));

        let n = now();
        assert!(read_error_retry_blocked(402, None, b"", n));
        assert!(read_error_retry_blocked(403, None, b"", n));
        assert!(read_error_retry_blocked(500, None, br#"{"error":{"details":[{"retryDelay"#, n));
        assert!(!read_error_retry_blocked(200, None, br#"{"error":{"details":[{"retryDelay"#, n));
        assert!(!read_error_retry_blocked(503, None, b"upstream conn", n));

        assert!(is_zero_output_malformed(" malformed_function_call ", false));
        assert!(is_zero_output_malformed("UNEXPECTED_TOOL_CALL", false));
        assert!(!is_zero_output_malformed("MALFORMED_RESPONSE", true));
        assert!(!is_zero_output_malformed("STOP", false));
    }

    #[test]
    fn executor_in_band() {
        assert_eq!(executor_in_band_status(br#"{"response":{"candidates":[]}}"#), None);
        assert_eq!(executor_in_band_status(br#"{"error":null,"response":{"candidates":[]}}"#), None);
        assert_eq!(executor_in_band_status(br#"{"details":[{"reason":"X"}]}"#), None);
        assert_eq!(
            executor_in_band_status(br#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED"}}"#),
            Some(429)
        );
        assert_eq!(executor_in_band_status(br#"{"error":{"code":"8"}}"#), Some(429));
        assert_eq!(executor_in_band_status(br#"{"error":{"status":"UNAVAILABLE"}}"#), Some(503));
        assert_eq!(executor_in_band_status(br#"{"error":"boom"}"#), Some(502));
        assert_eq!(executor_in_band_status(br#"{"response":{"error":"boom"}}"#), None);
        assert_eq!(
            executor_in_band_status(br#"{"response":{"error":{"code":16}}}"#),
            Some(401)
        );
        assert_eq!(
            executor_in_band_status(unwrap_rpc(br#"[{"error":{"code":403,"status":"PERMISSION_DENIED"}}]"#)),
            Some(403)
        );
    }

    #[test]
    fn zero_output_detection() {
        let mk = |parts: &str, fr: &str| {
            format!(r#"{{"response":{{"candidates":[{{"content":{{"parts":{parts}}},"finishReason":"{fr}"}}]}}}}"#)
        };
        assert_eq!(
            zero_output_finish(mk("[]", "MALFORMED_FUNCTION_CALL").as_bytes()).as_deref(),
            Some("MALFORMED_FUNCTION_CALL")
        );
        // 只有思考内容也算零输出
        assert!(zero_output_finish(mk(r#"[{"text":"hmm","thought":true}]"#, "UNEXPECTED_TOOL_CALL").as_bytes()).is_some());
        assert!(zero_output_finish(mk(r#"[{"text":"  "}]"#, "malformed_response").as_bytes()).is_some());
        assert!(zero_output_finish(mk(r#"[{"functionCall":{}}]"#, "MALFORMED_FUNCTION_CALL").as_bytes()).is_some());
        // 可见输出
        assert!(zero_output_finish(mk(r#"[{"text":"hi"}]"#, "MALFORMED_FUNCTION_CALL").as_bytes()).is_none());
        assert!(zero_output_finish(mk(r#"[{"functionCall":{"name":"f"}}]"#, "MALFORMED_FUNCTION_CALL").as_bytes()).is_none());
        assert!(zero_output_finish(mk(r#"[{"function_call":{"args":{"a":1}}}]"#, "MALFORMED_FUNCTION_CALL").as_bytes()).is_none());
        assert!(zero_output_finish(mk(r#"[{"inlineData":{"data":"AA=="}}]"#, "MALFORMED_RESPONSE").as_bytes()).is_none());
        assert!(zero_output_finish(mk(r#"[{"fileData":{"file_uri":"gs://x"}}]"#, "MALFORMED_RESPONSE").as_bytes()).is_none());
        assert!(zero_output_finish(mk(r#"[{"codeExecutionResult":{"outcome":"OK"}}]"#, "MALFORMED_RESPONSE").as_bytes()).is_none());
        assert!(zero_output_finish(mk(r#"[{"audioTranscription":{"text":1}}]"#, "MALFORMED_RESPONSE").as_bytes()).is_some());
        // 正常结束不算
        assert!(zero_output_finish(mk("[]", "STOP").as_bytes()).is_none());
        // 未包裹 + snake_case finish_reason + grounding
        assert!(zero_output_finish(br#"{"candidates":[{"finish_reason":"MALFORMED_FUNCTION_CALL"}]}"#).is_some());
        assert!(zero_output_finish(
            br#"{"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL","groundingMetadata":{"groundingChunks":[{}]}}]}"#
        )
        .is_none());
        assert!(zero_output_finish(b"not json").is_none());
    }
}

#[cfg(test)]
mod oauth_error_tests {
    use super::*;

    #[test]
    fn format_oauth_error_body_variants() {
        let f = |s: &str| format_oauth_error_body(s.as_bytes());
        assert_eq!(f(r#"{"error":"invalid_grant","error_description":"Bad Request"}"#), "invalid_grant: Bad Request");
        assert_eq!(f(r#"{"error":"invalid_grant","error_description":"INVALID_GRANT"}"#), "invalid_grant");
        assert_eq!(f(r#"{"error":"invalid_grant"}"#), "invalid_grant");
        assert_eq!(f(r#"{"error":"","error_description":"only desc"}"#), "only desc");
        assert_eq!(f("\u{feff}  {\"error\":\"x\"}  "), "x");
        // in-band RPC
        assert_eq!(
            f(r#"{"error":{"code":403,"status":"PERMISSION_DENIED","message":"nope"}}"#),
            "code=403, status=PERMISSION_DENIED, nope"
        );
        // 其它 JSON
        assert_eq!(f(r#"{"foo":1}"#), "");
        assert_eq!(f(r#"[1,2]"#), "");
        assert_eq!(f(r#"{"error_description":"desc only"}"#), "desc only");
        // 坏 JSON 以 { 开头
        assert_eq!(f("{not json"), "");
        assert_eq!(f(""), "");
        // 纯文本：空白折叠 + 脱敏 + 截断
        assert_eq!(f("bad   \n gateway ya29.secretTOKEN"), "bad gateway [REDACTED]");
        let long = "a ".repeat(400);
        let out = f(&long);
        assert_eq!(out.len(), MAX_FALLBACK_SNIPPET);
        assert!(out.ends_with("..."));
    }

    #[test]
    fn terminal_grant_classification() {
        let t = |st: u16, s: &str| terminal_grant_error(st, s.as_bytes());
        for code in ["invalid_client", "unauthorized_client", "invalid_rapt", "token_revoked", "refresh_token_revoked", "refresh_token_expired"] {
            assert_eq!(t(400, &format!(r#"{{"error":"{code}"}}"#)), Some(code));
        }
        assert_eq!(t(401, r#"{"error":" INVALID_CLIENT "}"#), Some("invalid_client"));
        assert_eq!(t(400, r#"{"error":"invalid_grant","error_subtype":"invalid_rapt"}"#), Some("invalid_rapt"));
        assert_eq!(t(400, r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#), Some("invalid_grant"));
        assert_eq!(t(403, r#"{"error":"invalid_grant","error_description":"Refresh token revoked"}"#), Some("invalid_grant"));
        // invalid_grant 但描述不是吊销 → 非终止（如 code 错）
        assert_eq!(t(400, r#"{"error":"invalid_grant","error_description":"Bad Request"}"#), None);
        assert_eq!(t(400, r#"{"error":"invalid_grant"}"#), None);
        assert_eq!(t(500, r#"{"error":"invalid_client"}"#), None);
        assert_eq!(t(429, r#"{"error":"invalid_client"}"#), None);
        assert_eq!(t(400, r#"{"error":{"code":400}}"#), None);
        assert_eq!(t(400, "garbage"), None);
    }

    #[test]
    fn terminal_grant_display() {
        let e = TerminalGrant { code: "invalid_grant", detail: "invalid_grant: Token has been expired or revoked.".into() };
        assert_eq!(
            e.to_string(),
            "antigravity refresh token is no longer valid (invalid_grant); sign in again: invalid_grant: Token has been expired or revoked."
        );
        let e = TerminalGrant { code: "invalid_client", detail: "invalid_client".into() };
        assert_eq!(e.to_string(), "antigravity refresh token is no longer valid (invalid_client); sign in again");
        let any: anyhow::Error = TerminalGrant { code: "token_revoked", detail: String::new() }.into();
        assert_eq!(any.downcast_ref::<TerminalGrant>().map(|t| t.code), Some("token_revoked"));
    }

    #[test]
    fn redaction() {
        assert_eq!(redact_secrets("tok ya29.a0AfB_x-y.z end"), "tok [REDACTED] end");
        assert_eq!(redact_secrets("rt=1//0gAbC_d-e"), "rt=[REDACTED]");
        assert_eq!(redact_secrets("key sk-abcdefghijklmnop123"), "key [REDACTED]");
        assert_eq!(redact_secrets("key sk-short"), "key sk-short");
        assert_eq!(redact_secrets("https://x/?a=1&plt=SECRET&b=2"), "https://x/?a=1&plt=[REDACTED]&b=2");
        assert_eq!(redact_secrets("PLT=abc"), "plt=[REDACTED]");
        assert_eq!(redact_secrets("xplt=abc"), "xplt=abc");
        assert_eq!(redact_secrets(""), "");
    }

    #[test]
    fn truncate_on_char_boundary() {
        assert_eq!(truncate_utf8("héllo", 2), "h");
        assert_eq!(truncate_utf8("abc", 10), "abc");
        assert_eq!(truncate_utf8("中文", 4), "中");
    }

    #[test]
    fn summary_fallbacks() {
        let mut e = InBandError::default();
        assert_eq!(e.summary(), "unknown RPC error");
        e.scope_insufficient = true;
        assert_eq!(e.summary(), "reason=ACCESS_TOKEN_SCOPE_INSUFFICIENT");
        let e = InBandError { status: "UNAUTHENTICATED".into(), message: "unauthenticated".into(), ..Default::default() };
        assert_eq!(e.summary(), "status=UNAUTHENTICATED");
    }
}

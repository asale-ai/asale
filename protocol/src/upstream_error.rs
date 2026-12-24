//! Structured diagnostics and bounded, redacted excerpts of upstream errors.

use serde_json::{Value, json};

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub kind: Option<&'static str>,
    pub code: Option<&'static str>,
    pub param: Option<String>,
    pub reason: Option<&'static str>,
}

fn known<'a>(value: &str, choices: &'a [&'static str]) -> Option<&'static str> {
    choices.iter().copied().find(|choice| *choice == value)
}

fn kind(value: &str) -> Option<&'static str> {
    known(value, &[
        "invalid_request_error", "authentication_error", "permission_error",
        "not_found_error", "resource_not_found_error", "request_too_large",
        "rate_limit_error", "billing_error", "invalid_request", "insufficient_quota",
        "overloaded_error", "api_error", "server_error",
    ])
}

fn code(value: &str) -> Option<&'static str> {
    known(value, &[
        "claude_code_version_too_old", "invalid_encrypted_content", "context_length_exceeded",
        "model_not_found", "unsupported_value", "invalid_value", "invalid_type",
        "missing_required_parameter", "unknown_parameter", "unsupported_parameter",
        "invalid_api_key", "insufficient_quota", "credits_required", "rate_limit_exceeded",
        "moderation_blocked", "content_policy_violation", "invalid_image", "image_too_large",
        "image_dimensions_too_large",
    ])
}

fn param(value: &str) -> Option<String> {
    const ROOTS: &[&str] = &[
        "model", "messages", "tools", "tool_choice", "temperature", "top_p", "top_k",
        "max_tokens", "max_completion_tokens", "response_format", "stream", "thinking",
        "reasoning_effort", "input", "instructions", "reasoning", "include", "store", "text",
        "prompt_cache_key", "parallel_tool_calls", "service_tier", "max_output_tokens",
        "system", "output_config", "metadata", "stop_sequences", "anthropic-beta", "anthropic-version",
    ];
    const FIELDS: &[&str] = &[
        "role", "content", "type", "text", "name", "input", "id", "tool_use_id", "tool_calls",
        "function", "arguments", "encrypted_content", "source", "data", "url", "media_type",
        "input_schema", "description", "cache_control", "budget_tokens", "effort", "format",
        "required", "properties", "schema", "signature", "thinking", "is_error", "custom",
    ];
    if value.len() > 96 { return None; }
    let end_field = |s: &str| s.find(['.', '[']).unwrap_or(s.len());
    let (root, mut rest) = value.split_at(end_field(value));
    known(root, ROOTS)?;
    let mut out = root.to_string();
    while !rest.is_empty() {
        if let Some(field) = rest.strip_prefix('.') {
            let (field, tail) = field.split_at(end_field(field));
            // Anthropic spells indices as dot segments (`tools.73.custom.input_schema`);
            // render them in the bracket form the rest of the vocabulary uses.
            if !field.is_empty() && field.len() <= 6 && field.bytes().all(|b| b.is_ascii_digit()) {
                out.push('[');
                out.push_str(field);
                out.push(']');
            } else {
                known(field, FIELDS)?;
                out.push('.');
                out.push_str(field);
            }
            rest = tail;
        } else if let Some(index) = rest.strip_prefix('[') {
            let (index, tail) = index.split_once(']')?;
            if index.is_empty() || index.len() > 6 || !index.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            out.push('[');
            out.push_str(index);
            out.push(']');
            rest = tail;
        } else {
            return None;
        }
    }
    Some(out)
}

pub const VERIFICATION_REQUIRED: &str = "verification_required";
pub const TOS_VIOLATION: &str = "tos_violation";

fn reports_account_tos_suspension(message: &str) -> bool {
    let message = message.trim_start().to_ascii_lowercase();
    message.starts_with("this service has been disabled in this account for violation of terms of service")
        || message.starts_with("your access to antigravity has been temporarily suspended due to violating the terms of service")
}

fn has_google_reason(error: &Value, reason: &str) -> bool {
    error["details"].as_array().is_some_and(|details| {
        details.iter().any(|detail| {
            detail["@type"] == "type.googleapis.com/google.rpc.ErrorInfo"
                && detail["reason"] == reason
        })
    })
}

const REASONS: &[(&str, &str)] = &[
    ("client_version", "The upstream requires a newer Claude Code version"),
    ("context_length", "The request exceeds the model context limit"),
    ("tool_pairing", "The upstream rejected the tool call and result pairing"),
    ("tool_schema", "The upstream rejected the tool schema"),
    ("extra_usage", "The upstream requires extra usage for this request"),
    ("insufficient_balance", "The upstream reported insufficient balance"),
    ("unsupported_parameter", "The upstream does not support a request parameter"),
    ("missing_parameter", "The upstream requires a missing parameter"),
    ("invalid_encrypted_content", "The upstream rejected encrypted content"),
    ("invalid_max_tokens", "The upstream rejected the max_tokens setting"),
    ("invalid_signature", "The upstream rejected a thinking block signature"),
    ("invalid_thinking", "The upstream rejected the thinking configuration"),
    ("invalid_messages", "The upstream rejected the messages structure"),
    ("beta_header", "The upstream rejected an Anthropic beta header"),
    ("prefill", "The model does not accept an assistant prefill: the conversation must end with a user message"),
    ("image_dimensions", "An input image exceeds the upstream's size limit"),
    (VERIFICATION_REQUIRED, "The upstream requires the account holder to complete verification"),
    (TOS_VIOLATION, "The upstream suspended this account's access to the service for a Terms of Service violation"),
    ("content_policy", "The upstream blocked the request under its content policy"),
    // A label only: the vendor's own words travel beside it, and a sentence
    // saying that nothing matched explains nothing to whoever reads the error.
    ("not_classified", ""),
];

fn classify_message(message: &str, code: Option<&str>) -> Option<&'static str> {
    let m = message.to_ascii_lowercase();
    Some(if reports_account_tos_suspension(message) {
        TOS_VIOLATION
    } else if matches!(m.trim().trim_end_matches('.'), "verify your account to continue" | "identity verification is required to continue") {
        VERIFICATION_REQUIRED
    } else if code == Some("claude_code_version_too_old") || (m.contains("claude code") && m.contains("or newer is required")) {
        "client_version"
    } else if code == Some("context_length_exceeded") || m.contains("prompt is too long") || m.contains("maximum context length") {
        "context_length"
    } else if m.contains("assistant message prefill") || m.contains("must end with a user message") {
        // Ahead of everything that merely mentions a model: this is about the
        // last message, and no seller of that model answers it differently.
        "prefill"
    } else if code == Some("image_dimensions_too_large") || (m.contains("image") && m.contains("dimensions")) {
        "image_dimensions"
    } else if m.contains("tool_use") && m.contains("tool_result") {
        "tool_pairing"
    } else if m.contains("input_schema") || m.contains("tool schema") {
        "tool_schema"
    } else if m.contains("extra usage") {
        "extra_usage"
    } else if m.contains("insufficient balance") || m.contains("balance is insufficient") || m.contains("credit balance is too low") {
        "insufficient_balance"
    } else if code == Some("unsupported_parameter") || m.contains("unsupported parameter") {
        "unsupported_parameter"
    } else if code == Some("missing_required_parameter") || m.contains("missing required parameter") {
        "missing_parameter"
    } else if code == Some("invalid_encrypted_content") {
        "invalid_encrypted_content"
    } else if m.contains("anthropic-beta") {
        "beta_header"
    } else if m.contains("signature") && m.contains("thinking") {
        // A `thinking` block replayed with a signature this upstream did not
        // mint. It is in the buyer's history, so every seller refuses it alike.
        "invalid_signature"
    } else if m.contains("thinking") && (m.contains("budget_tokens") || m.contains("thinking is not supported")) {
        "invalid_thinking"
    } else if m.contains("max_tokens") {
        "invalid_max_tokens"
    } else if m.starts_with("messages[") || m.starts_with("messages:") {
        "invalid_messages"
    } else if matches!(code, Some("moderation_blocked" | "content_policy_violation"))
        || m.contains("content was flagged") || m.contains("content policy") || m.contains("usage policy")
    {
        "content_policy"
    } else if !m.trim().is_empty() {
        "not_classified"
    } else {
        return None;
    })
}

impl Diagnostic {
    pub fn from_body(body: &str) -> Self {
        let Ok(value) = serde_json::from_str::<Value>(body) else {
            return Self { reason: reports_account_tos_suspension(body.trim()).then_some(TOS_VIOLATION), ..Self::default() };
        };
        let value = value.as_array().and_then(|items| items.first()).unwrap_or(&value);
        let value = value.get("response").filter(|response| response.get("error").is_some()).unwrap_or(value);
        let e = value.get("error").filter(|e| e.is_object()).unwrap_or(value);
        let code = [e["code"].as_str(), e["details"]["error_code"].as_str()]
            .into_iter().flatten().find_map(code);
        let message = raw_message(value).unwrap_or_default();
        let path = e["param"].as_str().and_then(param).or_else(|| {
            // Anthropic often puts the field path before a colon, not in `param`.
            message.split_once(':').and_then(|(path, _)| param(path.trim()))
        });
        let reason = if has_google_reason(e, "TOS_VIOLATION") || reports_account_tos_suspension(message) {
            Some(TOS_VIOLATION)
        } else if has_google_reason(e, "VALIDATION_REQUIRED") {
            Some(VERIFICATION_REQUIRED)
        } else {
            classify_message(message, code)
        };
        Self { kind: e["type"].as_str().and_then(kind), code, param: path, reason }
    }

    /// Text format understood by existing gateway versions. Validate again on
    /// receipt: a seller is not a trusted source of diagnostic labels.
    pub fn from_summary(status: u16, summary: &str) -> Self {
        let mut words = summary.split_ascii_whitespace();
        if words.next().and_then(|s| s.parse::<u16>().ok()) != Some(status) {
            return Self::default();
        }
        let mut diagnostic = Self::default();
        for word in words {
            if let Some(value) = word.strip_prefix("code=") {
                diagnostic.code = diagnostic.code.or_else(|| code(value));
            } else if let Some(value) = word.strip_prefix("param=") {
                diagnostic.param = diagnostic.param.or_else(|| param(value));
            } else if let Some(value) = word.strip_prefix("reason=") {
                diagnostic.reason = diagnostic.reason.or_else(|| known_reason(value));
            } else {
                diagnostic.kind = diagnostic.kind.or_else(|| kind(word));
                diagnostic.code = diagnostic.code.or_else(|| code(word));
            }
        }
        diagnostic
    }

    pub fn summary(&self, status: u16) -> String {
        let mut out = status.to_string();
        for (prefix, value) in [("", self.kind), ("code=", self.code), ("param=", self.param.as_deref()), ("reason=", self.reason)] {
            if let Some(value) = value {
                out.push(' ');
                out.push_str(prefix);
                out.push_str(value);
            }
        }
        out
    }

    pub fn message(&self) -> Option<&'static str> {
        REASONS.iter()
            .find_map(|(reason, message)| (Some(*reason) == self.reason).then_some(*message))
            .filter(|message| !message.is_empty())
    }

    pub fn fields(&self, status: u16) -> Value {
        json!({"status": status, "type": self.kind, "code": self.code,
            "param": self.param, "message": self.message(), "reason": self.reason})
    }
}

fn known_reason(value: &str) -> Option<&'static str> {
    REASONS.iter().find_map(|(reason, _)| (*reason == value).then_some(*reason))
}

/// Wire detail starts with the legacy summary. New sellers append a separate
/// line with the redacted vendor message. Platform lanes can also supply JSON.
///
/// The summary's `reason` is whatever the seller's build could name. When it
/// named nothing, the vendor's own words on the second line are classified
/// here, by the reader's table: a refusal learned about after a seller was
/// installed is recognised as soon as the gateway knows it.
pub fn diagnostic(status: u16, detail: &str) -> Diagnostic {
    if detail.trim_start().starts_with(['{', '[']) {
        return Diagnostic::from_body(detail);
    }
    let mut lines = detail.lines();
    let mut diagnostic = Diagnostic::from_summary(status, lines.next().unwrap_or_default());
    if matches!(diagnostic.reason, None | Some("not_classified")) {
        let said = lines.map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
        diagnostic.reason = classify_message(said, diagnostic.code).or(diagnostic.reason);
    }
    diagnostic
}

/// Encode an upstream error event carried inside an otherwise successful SSE response.
pub fn stream_failure(value: &Value, event: &str) -> Option<(u16, String)> {
    let kind = value["type"].as_str().unwrap_or(event);
    let error = value.get("error").or_else(|| value.pointer("/response/error"));
    if !matches!(kind, "error" | "response.failed")
        && !matches!(event, "error" | "response.failed")
        && !error.is_some_and(Value::is_object)
    {
        return None;
    }
    let error = error.unwrap_or(value);
    let body = json!({"error": error}).to_string();
    let diagnostic = Diagnostic::from_body(&body);
    // A stream has no status line, so the event's own words decide what it
    // would have been. Responses streams name no `type` at all: a refused
    // prompt and an overloaded backend arrive in the same `response.failed`.
    let said = |needle: &str| {
        [error["code"].as_str(), error["message"].as_str()].into_iter().flatten()
            .any(|text| text.to_ascii_lowercase().contains(needle))
    };
    let status = match (error["type"].as_str(), diagnostic.code, diagnostic.reason) {
        (Some("invalid_request_error"), ..) => 400,
        (Some("request_too_large"), ..) => 413,
        (Some("rate_limit_error"), ..) | (_, Some("rate_limit_exceeded"), _) => 429,
        (Some("overloaded_error"), ..) => 529,
        (_, Some("context_length_exceeded" | "invalid_encrypted_content" | "invalid_image" | "image_too_large"), _)
        | (_, _, Some("context_length" | "content_policy" | "prefill" | "image_dimensions" | "tool_pairing" | "tool_schema")) => 400,
        _ if said("overloaded") => 529,
        _ => 502,
    };
    let mut detail = diagnostic.summary(status);
    if let Some(excerpt) = extract_message(&body, None) {
        detail.push('\n');
        detail.push_str(&excerpt);
    }
    Some((status, detail))
}

/// The vendor's words in a relay error's `detail`, redacted.
///
/// Three shapes arrive here: a JSON body (platform lanes), the legacy summary
/// with the message on the lines after it (sellers), and a body that is
/// neither — a proxy's HTML page, a bare sentence. A summary on its own carries
/// labels and no words, so it yields nothing.
pub fn vendor_message(detail: &str) -> Option<String> {
    let detail = detail.trim();
    if detail.starts_with('{') || detail.starts_with('[') {
        return extract_message(detail, None);
    }
    let (first, rest) = detail.split_once('\n').unwrap_or((detail, ""));
    if first.split_ascii_whitespace().next().is_some_and(|word| word.parse::<u16>().is_ok()) {
        return sanitize_message(rest, None);
    }
    excerpt(detail)
}

/// Stronger than the general relay classification. Only a structured Claude
/// refusal may disable sales or block the same account across other models.
pub fn claude_account_disabled(status: u16, detail: &str) -> bool {
    matches!(status, 400 | 403)
        && matches!(diagnostic(status, detail).kind, Some("invalid_request_error" | "permission_error"))
        && account_disabled(detail)
}

/// A structured Claude refusal that requires the account holder to verify.
/// Bare text is deliberately rejected so request content cannot pause an account.
pub fn claude_verification_required(status: u16, detail: &str) -> bool {
    if !matches!(status, 400 | 403) { return false; }
    let d = diagnostic(status, detail);
    matches!(d.kind, Some("invalid_request_error" | "permission_error"))
        && d.reason == Some(VERIFICATION_REQUIRED)
}

#[test]
fn claude_verification_requires_structured_refusal() {
    let raw = r#"{"error":{"type":"invalid_request_error","message":"Identity verification is required to continue."}}"#;
    assert!(claude_verification_required(400, raw));
    assert!(!claude_verification_required(429, raw));
    assert!(!claude_verification_required(400, "Identity verification is required to continue."));
}

/// Inspect only the vendor message in the raw response or the redacted
/// summary. A disabled tool or quoted input must not suspend an account.
pub fn account_disabled(detail: &str) -> bool {
    let Some(message) = vendor_message(detail) else { return false };
    let text = message.trim().to_ascii_lowercase();
    let subject = ["this ", "your ", "the "].iter().find_map(|prefix| text.strip_prefix(prefix)).unwrap_or(&text);
    ["organization", "account", "workspace"].iter().any(|noun| {
        subject.strip_prefix(noun).and_then(|rest| rest.strip_prefix(" has been disabled"))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', ':', '!']))
    })
}

/// Where a vendor puts the sentence that explains its error. Most nest it as
/// `error.message`; xAI sends `error` as the sentence itself, and gateways in
/// front of a vendor answer with a bare `message`, `detail` or `msg`.
fn raw_message(value: &Value) -> Option<&str> {
    let value = value.as_array().and_then(|items| items.first()).unwrap_or(value);
    let error = value.get("error").unwrap_or(value);
    [error.get("message"), Some(error), value.get("message"), value.get("detail"), value.get("msg")]
        .into_iter().flatten().find_map(Value::as_str)
}

/// Extract only the vendor's message. The rest of its body may contain request
/// data, credentials or account metadata. A body that is not JSON at all is
/// read as text, markup removed.
pub fn extract_message(body: &str, credential: Option<&str>) -> Option<String> {
    match serde_json::from_str::<Value>(body) {
        Ok(value) => sanitize_message(raw_message(&value)?, credential),
        Err(_) => sanitize_message(&without_markup(body), credential),
    }
}

/// A bounded, redacted rendering of free text that is about to leave this
/// process: a transport error, a local failure, a non-JSON upstream body.
pub fn excerpt(text: &str) -> Option<String> {
    sanitize_message(&without_markup(text), None)
}

/// Only a document is stripped: a sentence may say `<` and mean it.
fn without_markup(text: &str) -> String {
    if !text.trim_start().starts_with('<') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn sanitize_message(message: &str, credential: Option<&str>) -> Option<String> {
    let redacted;
    let message = if let Some(credential) = credential.filter(|value| !value.is_empty()) {
        redacted = message.replace(credential, "[redacted]");
        &redacted
    } else {
        message
    };
    let message = redact_secrets(message);
    let text = message.split_whitespace().map(|word| {
        if word.contains('@') || word.contains("://")
            || ["org-", "org_", "acct-", "acct_", "proj_"].iter().any(|prefix| word.contains(prefix)) {
            "[redacted]"
        } else {
            word
        }
    }).collect::<Vec<_>>().join(" ");
    let mut excerpt = String::new();
    for ch in text.chars().filter(|c| !c.is_control()) {
        if excerpt.len() + ch.len_utf8() > 700 {
            break;
        }
        excerpt.push(ch);
    }
    (!excerpt.is_empty()).then_some(excerpt)
}

/// Mask recognizable credential prefixes, JWTs, and authorization values.
pub fn redact_secrets(detail: &str) -> String {
    /// Vendor key prefixes, longest first so `sk-ant-…` is not matched — and
    /// then measured — as a bare `sk-`.
    const PREFIXES: &[&str] = &["sk-ant-", "sk-proj-", "sk-or-", "sk-", "xai-", "gsk_", "ghp_", "AIza"];
    /// Header names whose value is a bearer whatever the body's shape.
    const LABELS: &[&str] = &["authorization", "x-api-key", "api-key", "bearer "];
    const MASK: &str = "[redacted]";

    let c: Vec<char> = detail.chars().collect();
    let lower: Vec<char> = detail.to_ascii_lowercase().chars().collect();
    // `to_ascii_lowercase` is 1:1 on chars, so the two indexes agree.
    let starts_with = |at: usize, needle: &str, hay: &[char]| -> bool {
        needle.chars().enumerate().all(|(o, ch)| hay.get(at + o) == Some(&ch))
    };

    let mut out = String::with_capacity(detail.len());
    let mut i = 0;
    while i < c.len() {
        // `authorization: Bearer xyz`, `"x-api-key":"xyz"`. The label stays so
        // the message still reads; the value does not.
        if let Some(label) = LABELS.iter().find(|l| starts_with(i, l, &lower)) {
            out.extend(&c[i..i + label.chars().count()]);
            i += label.chars().count();
            while i < c.len() && matches!(c[i], ':' | '=' | ' ' | '"' | '\'') {
                out.push(c[i]);
                i += 1;
            }
            let start = i;
            while i < c.len() && !matches!(c[i], '"' | '\'' | ',' | '}' | '\n' | '\r' | '<' | ';') {
                i += 1;
            }
            if i > start {
                out.push_str(MASK);
            }
            continue;
        }
        // A vendor-prefixed key, which is only a key once it has a body: the
        // literal `sk-` in "your sk- key is invalid" is left alone.
        if let Some(p) = PREFIXES.iter().find(|p| starts_with(i, p, &c)) {
            let mut j = i + p.chars().count();
            while j < c.len() && (c[j].is_ascii_alphanumeric() || matches!(c[j], '-' | '_')) {
                j += 1;
            }
            if j - (i + p.chars().count()) >= 8 {
                out.push_str(MASK);
                i = j;
                continue;
            }
        }
        // `eyJ…` — a JWT header is base64 of `{"`, and nothing else in an error
        // body opens that way and then runs this long.
        if starts_with(i, "eyJ", &c) {
            let mut j = i;
            while j < c.len() && (c[j].is_ascii_alphanumeric() || matches!(c[j], '-' | '_' | '.')) {
                j += 1;
            }
            if j - i > 20 {
                out.push_str(MASK);
                i = j;
                continue;
            }
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_claude_refusals_can_disable_selling() {
        let raw = r#"{"error":{"type":"invalid_request_error","message":"This organization has been disabled."}}"#;
        assert!(claude_account_disabled(400, raw));
        assert!(claude_account_disabled(400, "400 invalid_request_error reason=not_classified\nThis organization has been disabled. An organization admin can appeal."));
        assert!(!claude_account_disabled(429, raw));
        assert!(!claude_account_disabled(403, "This organization has been disabled."));
        assert!(!claude_account_disabled(400, r#"{"error":{"type":"invalid_request_error","message":"This tool has been disabled for your organization."}}"#));
        assert!(!claude_account_disabled(400, "400 rate_limit_error\nThis organization has been disabled."));
    }

    #[test]
    fn disabled_account_matches_only_the_subject_of_the_vendor_error() {
        assert!(account_disabled(r#"{"error":{"message":"This organization has been disabled. An admin can appeal."}}"#));
        assert!(account_disabled("400 invalid_request_error reason=not_classified\nYour account has been disabled."));
        assert!(!account_disabled(r#"{"error":{"message":"Invalid request"},"input":"This organization has been disabled."}"#));
        assert!(!account_disabled("A tool in your organization has been disabled."));
        assert!(!account_disabled("This organization has been disabled?"));
    }

    #[test]
    fn vendor_excerpt_preserves_reason_without_credentials_or_extra_fields() {
        let raw = r#"{"error":{"type":"invalid_request_error","message":"Image media type does not match. Contact support@example.com with seller-credential or sk-ant-api03-AbCdEfGh12345678.","metadata":"private"}}"#;
        let text = extract_message(raw, Some("seller-credential")).unwrap();
        assert_eq!(text, "Image media type does not match. Contact [redacted] with [redacted] or [redacted].");
        let detail = format!("400 invalid_request_error reason=not_classified\n{text}");
        assert_eq!(diagnostic(400, &detail).reason, Some("not_classified"));
        assert_eq!(vendor_message(&detail), Some(text));
        assert!(vendor_message("400 invalid_request_error").is_none());
    }

    #[test]
    fn recognizes_account_verification_from_google_and_older_publishers() {
        let detail = "403 reason=not_classified\nVerify your account to continue.";
        assert_eq!(diagnostic(403, detail).reason, Some(VERIFICATION_REQUIRED));
        let body = json!({"error":{"details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED"}]}});
        assert_eq!(diagnostic(403, &body.to_string()).summary(403), "403 reason=verification_required");
        assert_ne!(diagnostic(403, "403 reason=not_classified\nRequest forbidden").reason, Some(VERIFICATION_REQUIRED));
    }

    #[test]
    fn classifies_google_tos_refusals_without_calling_every_403_a_suspension() {
        let text = "This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product.";
        let typed = json!({"error": {"details": [{
            "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "TOS_VIOLATION"
        }]}});
        for body in [typed.to_string(), json!([{"response": typed}]).to_string(), json!({"error": {"message": text}}).to_string(), text.to_owned()] {
            assert_eq!(Diagnostic::from_body(&body).summary(403), "403 reason=tos_violation");
        }
        assert_eq!(diagnostic(403, &format!("403 reason=not_classified\n{text}")).reason, Some(TOS_VIOLATION));
        for body in [r#"{"error":{"message":"Request not allowed"}}"#,
                     r#"{"error":{"details":[{"reason":"TOS_VIOLATION"}]}}"#,
                     r#"{"error":{"message":"The submitted prompt violates the Terms of Service."}}"#] {
            assert_ne!(Diagnostic::from_body(body).reason, Some(TOS_VIOLATION));
        }
    }

    #[test]
    fn the_reader_names_what_an_older_seller_could_not() {
        // A seller whose table predates `prefill` still forwards the words.
        let detail = "400 invalid_request_error reason=not_classified\nThis model does not support assistant message prefill. The conversation must end with a user message.";
        assert_eq!(diagnostic(400, detail).reason, Some("prefill"));
        // What the seller did name stands; its words are not second-guessed.
        let named = "400 invalid_request_error reason=tool_schema\nprompt is too long";
        assert_eq!(diagnostic(400, named).reason, Some("tool_schema"));
        // Nothing said, nothing learned.
        assert_eq!(diagnostic(400, "400 invalid_request_error reason=not_classified").reason, Some("not_classified"));
        assert_eq!(diagnostic(400, "400 invalid_request_error").reason, None);
    }

    #[test]
    fn anthropic_path_and_reason_survive_without_prose() {
        let diagnostic = Diagnostic::from_body(r#"{"error":{"type":"invalid_request_error","message":"messages[12].content[0]: tool_result did not match tool_use sk-secret"}}"#);
        assert_eq!(diagnostic.param.as_deref(), Some("messages[12].content[0]"));
        assert_eq!(diagnostic.reason, Some("tool_pairing"));
        let summary = diagnostic.summary(400);
        assert!(!summary.contains("sk-secret"));
        assert_eq!(Diagnostic::from_summary(400, &summary), diagnostic);
    }

    #[test]
    fn anthropic_dotted_tool_index_keeps_its_path() {
        let diagnostic = Diagnostic::from_body(r#"{"type":"error","error":{"type":"invalid_request_error","message":"tools.73.custom.input_schema: JSON schema is invalid. It must match JSON Schema draft 2020-12"}}"#);
        assert_eq!(diagnostic.param.as_deref(), Some("tools[73].custom.input_schema"));
        assert_eq!(diagnostic.reason, Some("tool_schema"));
        assert_eq!(Diagnostic::from_summary(400, &diagnostic.summary(400)), diagnostic);
    }

    #[test]
    fn a_forged_thinking_signature_is_named() {
        let diagnostic = Diagnostic::from_body(r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block"}}"#);
        assert_eq!(diagnostic.param.as_deref(), Some("messages[1].content[0]"));
        assert_eq!(diagnostic.reason, Some("invalid_signature"));
        assert_eq!(Diagnostic::from_summary(400, &diagnostic.summary(400)), diagnostic);
    }

    #[test]
    fn rejects_untrusted_fields_in_json_and_legacy_summaries() {
        let diagnostic = Diagnostic::from_body(r#"{"error":{"type":"secretWord","code":"tok-secret","param":"input[0].secretWord","message":"name@example.invalid private content"}}"#);
        assert_eq!(diagnostic.summary(400), "400 reason=not_classified");
        let legacy = Diagnostic::from_summary(400, "400 invalid_request_error code=tok-secret param=input[0].secretWord reason=secretWord");
        assert_eq!(legacy.summary(400), "400 invalid_request_error");
        assert_eq!(Diagnostic::from_summary(429, &legacy.summary(400)), Diagnostic::default());
    }
    /// The four refusals that made up most of a night's unexplained 400s: each
    /// was reaching the gateway as `reason=not_classified`.
    #[test]
    fn requests_no_seller_can_serve_are_named() {
        for (message, code, reason) in [
            ("This model does not support assistant message prefill. The conversation must end with a user message.", None, "prefill"),
            ("messages.3.content.5.image.source.base64.data: At least one of the image dimensions exceed max allowed size for many-image requests", Some("image_dimensions_too_large"), "image_dimensions"),
            ("This content was flagged for possible cybersecurity risk.", None, "content_policy"),
        ] {
            let body = json!({"error": {"type": "invalid_request_error", "message": message, "details": {"error_code": code}}}).to_string();
            let diagnostic = Diagnostic::from_body(&body);
            assert_eq!(diagnostic.reason, Some(reason), "{message}");
            assert_eq!(Diagnostic::from_summary(400, &diagnostic.summary(400)), diagnostic, "{message}");
            assert!(diagnostic.message().is_some());
        }
        // The label survives for the gateway's retry logic; the sentence that
        // said nothing is gone.
        let unknown = Diagnostic::from_body(r#"{"error":{"message":"something new"}}"#);
        assert_eq!(unknown.reason, Some("not_classified"));
        assert_eq!(unknown.message(), None);
    }

    #[test]
    fn the_vendors_words_are_found_wherever_it_puts_them() {
        for body in [
            r#"{"error":{"message":"Incorrect API key provided"}}"#,
            r#"{"code":"invalid-argument","error":"Incorrect API key provided"}"#,
            r#"{"message":"Incorrect API key provided"}"#,
            r#"{"detail":"Incorrect API key provided"}"#,
            r#"[{"error":{"message":"Incorrect API key provided"}}]"#,
        ] {
            assert_eq!(extract_message(body, None).as_deref(), Some("Incorrect API key provided"), "{body}");
            assert_eq!(vendor_message(body).as_deref(), Some("Incorrect API key provided"), "{body}");
        }
        // A proxy's error page is still an explanation once the markup is gone.
        let page = "<html><head><title>502 Bad Gateway</title></head><body><h1>502 Bad Gateway</h1></body></html>";
        assert_eq!(vendor_message(page).as_deref(), Some("502 Bad Gateway 502 Bad Gateway"));
        // A sentence keeps its angle brackets.
        assert_eq!(excerpt("budget must be < 10 and > 0").as_deref(), Some("budget must be < 10 and > 0"));
        assert_eq!(excerpt("connect to https://api.example.com failed for sk-ant-api03-AbCdEfGh12345678").as_deref(),
            Some("connect to [redacted] failed for [redacted]"));
    }

    #[test]
    fn a_failed_stream_is_filed_by_what_it_says() {
        let failed = |error: Value| stream_failure(&json!({"type": "response.failed", "response": {"error": error}}), "response.failed").unwrap();
        let (status, detail) = failed(json!({"code": "server_error", "message": "Our servers are currently overloaded. Please try again later."}));
        assert_eq!(status, 529);
        assert_eq!(vendor_message(&detail).as_deref(), Some("Our servers are currently overloaded. Please try again later."));
        let (status, detail) = failed(json!({"code": "cyber_policy", "message": "This content was flagged for possible cybersecurity risk."}));
        assert_eq!((status, diagnostic(status, &detail).reason), (400, Some("content_policy")));
        assert_eq!(failed(json!({"code": "rate_limit_exceeded", "message": "slow down"})).0, 429);
        assert_eq!(failed(json!({"code": "context_length_exceeded", "message": "too big"})).0, 400);
        assert_eq!(failed(json!({"code": "server_error", "message": "boom"})).0, 502);
        let (status, _) = stream_failure(&json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}), "error").unwrap();
        assert_eq!(status, 529);
    }
}

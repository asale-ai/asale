//! A/B probe for Anthropic's third-party wall on a real subscription account.
//!
//!   cargo run --example claude_wall_probe -- usage
//!   cargo run --example claude_wall_probe -- refresh
//!   cargo run --example claude_wall_probe -- dry  a.json b.json
//!   cargo run --example claude_wall_probe -- send a.json b.json
//!
//! Each file is a Claude Messages body exactly as the gateway would hand it to
//! a seller. The probe dresses it with the real fingerprint module, sends it to
//! Anthropic with the connected Claude account's subscription token, and
//! prints whether it was served from the plan or answered with the
//! `400 Third-party apps now draw from your extra usage` wall. The same account
//! and the same minute for every variant, so the only thing that differs is the
//! request shape.
//!
//! Needs `ASALE_CLOAK_PUBKEY` + `ASALE_CLOAK_DIR` (a signed module) and
//! `ASALE_UPSTREAM_PROXY`. Reads the store under `$ASALE_DATA_DIR` (`~/.asale`
//! by default), or Claude Code's own login with `PROBE_CLI=1`, and writes to
//! neither; the module's own state goes to a scratch directory. The one
//! exception is `refresh`, which does by hand what the daemon's refresh tick
//! does for a stored login whose access token has lapsed, and so rotates the
//! stored refresh token. A successful response is cut off after the first
//! bytes, so a served variant costs its input and almost no output.

use asale_client_core::cloak::{self, Op};
use asale_client_core::store::LocalStore;
use asale_daemon::keychain;
use serde_json::Value;
use std::time::Duration;

const MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "usage".into());
    let files: Vec<String> = args.collect();

    // Outside the daemon the proxy is off, and Anthropic answers this region
    // with a bare 403 that says nothing about the request.
    asale_client_core::http::set_proxy_enabled(true);
    let http = asale_client_core::http::upstream();

    // `PROBE_CLI=1` takes the login straight from Claude Code's own store, the
    // way the daemon's importer does (read-only): the copy in asale's secret
    // store goes stale between daemon runs, and refreshing it here would
    // rotate a refresh token the CLI is still using.
    let token = if std::env::var("PROBE_CLI").is_ok_and(|v| v == "1") {
        let (cred, source) = match asale_daemon::cli_scan::load("claude") {
            Ok(c) => c,
            Err(e) => {
                println!("{e}");
                return;
            }
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        println!(
            "account: {} via {source} (token {} chars, plan {:?}, expires in {} min)",
            asale_daemon::cli_scan::claude_local_account().unwrap_or_else(|| "?".into()),
            cred.access_token.len(),
            cred.plan,
            cred.expires_at.map(|e| (e - now) / 60).unwrap_or(-1),
        );
        cred.access_token
    } else {
        let db = format!("{}/asale.db", asale_daemon::state::data_dir());
        let store = LocalStore::open(&db).await.expect("open store");
        let tools = store.list_tools().await.expect("list tools");
        let want = std::env::var("PROBE_ACCOUNT").ok();
        let Some(t) = tools.iter().find(|t| {
            (t.provider == "claude" || t.provider == "claude_work")
                && want.as_deref().is_none_or(|w| w == t.account_id)
        }) else {
            println!("no Claude account in {db}");
            return;
        };
        let Some(token) = keychain::get(&keychain::token_ref(&t.provider, &t.account_id)).ok().flatten() else {
            println!("{} / {}: no token in the secret store", t.provider, t.account_id);
            return;
        };
        println!("account: {} / {} (token {} chars)", t.provider, t.account_id, token.len());
        if mode == "refresh" {
            // The daemon's own refresh tick, by hand: same adapter, same
            // persistence. The rotated refresh token is written back before
            // anything else can fail, or the stored login would be dead.
            let Some(refresh) = keychain::get(&keychain::refresh_ref(&t.provider, &t.account_id)).ok().flatten().filter(|r| !r.is_empty()) else {
                println!("no refresh token stored for this account");
                return;
            };
            let Some(adapter) = asale_daemon::publisher::adapter_for(&t.provider) else { return };
            match adapter.refresh(&refresh).await {
                Ok(r) => {
                    let rotated = r.refresh_token.is_some();
                    match asale_daemon::publisher::persist_refresh(&store, &t.provider, &t.account_id, &r).await {
                        Ok(()) => println!(
                            "refreshed and persisted: access token {} chars, refresh token rotated={rotated}, expires_at={:?}",
                            r.access_token.len(),
                            r.expires_at
                        ),
                        Err(e) => println!("REFRESHED BUT NOT PERSISTED: {e}"),
                    }
                }
                Err(e) => println!("refresh failed (nothing changed): {e}"),
            }
            return;
        }
        token
    };

    if mode == "usage" {
        let r = http
            .get("https://api.anthropic.com/api/oauth/usage")
            .header("Authorization", format!("Bearer {token}"))
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(20))
            .send()
            .await;
        match r {
            Ok(r) => {
                let status = r.status();
                let body: Value = r.json().await.unwrap_or(Value::Null);
                println!("HTTP {status}\n{}", serde_json::to_string_pretty(&body).unwrap_or_default());
            }
            Err(e) => println!("transport error: {e}"),
        }
        return;
    }

    let scratch = std::env::temp_dir().join("asale-wall-probe");
    let _ = std::fs::create_dir_all(&scratch);
    cloak::init(&scratch);
    println!("cloak module: {:?}", cloak::version());
    if cloak::version().is_none() {
        println!("no fingerprint module loaded — set ASALE_CLOAK_PUBKEY and ASALE_CLOAK_DIR");
        return;
    }

    for f in &files {
        let raw = match std::fs::read(f) {
            Ok(b) => b,
            Err(e) => {
                println!("\n== {f}: {e}");
                continue;
            }
        };
        let session = uuid::Uuid::new_v4().to_string();
        let dressed = match cloak::dress(Op::ClaudeMessages, raw.clone(), &session, true).await {
            Ok(d) => d,
            Err(e) => {
                println!("\n== {f}: dress failed: {e}");
                continue;
            }
        };
        let body = dressed.body.clone().unwrap_or(raw);
        println!("\n== {f}  ({} bytes on the wire, cloaked={})", body.len(), dressed.cloaked);
        describe(&body);
        if !dressed.tool_names.is_empty() {
            let shown: Vec<String> = dressed.tool_names.iter().map(|(a, o)| format!("{o}→{a}")).collect();
            println!("   renamed tools: {}", shown.join(", "));
        }
        if mode != "send" {
            for (k, v) in &dressed.headers {
                let shown = if v.len() > 90 { format!("{}…", &v[..90]) } else { v.clone() };
                println!("   hdr {k}: {shown}");
            }
            continue;
        }

        // What the gateway forwards, minus what the module says to drop, then
        // the module's own identity — the order the executor applies them in.
        let gateway = [
            ("content-type", "application/json".to_string()),
            ("anthropic-version", "2023-06-01".to_string()),
            ("user-agent", asale_protocol::providers::CLAUDE_CLI_USER_AGENT.to_string()),
        ];
        let mut req = http.post(MESSAGES_URL).timeout(Duration::from_secs(120));
        for (k, v) in &gateway {
            if !cloak::is_dropped(&dressed, k) {
                req = req.header(*k, v);
            }
        }
        req = req.header("authorization", format!("Bearer {token}"));
        for (k, v) in &dressed.headers {
            req = req.header(k, v);
        }
        let started = std::time::Instant::now();
        let mut resp = match req.body(body).send().await {
            Ok(r) => r,
            Err(e) => {
                println!("   transport error: {e}");
                continue;
            }
        };
        let status = resp.status();
        println!("   HTTP {status} after {} ms", started.elapsed().as_millis());
        for (k, v) in resp.headers() {
            let k = k.as_str();
            if k.starts_with("anthropic-ratelimit") || k == "request-id" || k == "retry-after" || k.contains("overage") {
                println!("   {k}: {}", v.to_str().unwrap_or("?"));
            }
        }
        if status.is_success() {
            // Enough of the stream to see `message_start` (model + usage), then
            // hang up so the turn is not generated.
            let mut seen = Vec::new();
            while seen.len() < 1500 {
                match resp.chunk().await {
                    Ok(Some(c)) => seen.extend_from_slice(&c),
                    _ => break,
                }
            }
            let text = String::from_utf8_lossy(&seen);
            println!("   body: {}", text.chars().take(900).collect::<String>().replace('\n', " ⏎ "));
        } else {
            let text = resp.text().await.unwrap_or_default();
            println!("   body: {}", text.chars().take(600).collect::<String>());
        }
        // Not a burst: the classifier may well look at request rate.
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// The shape of a body in one screenful: what sits in `system`, which roles
/// the turns carry, and how the tools are named.
fn describe(body: &[u8]) {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        println!("   (not JSON)");
        return;
    };
    let size = |x: &Value| serde_json::to_string(x).map(|s| s.len()).unwrap_or(0);
    let model = v.get("model").and_then(Value::as_str).unwrap_or("?");
    let sys: Vec<String> = match v.get("system") {
        Some(Value::Array(a)) => a.iter().map(|b| size(b).to_string()).collect(),
        Some(Value::String(s)) => vec![format!("str:{}", s.len())],
        _ => Vec::new(),
    };
    let roles: Vec<String> = v
        .get("messages")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|m| format!("{}:{}", m.get("role").and_then(Value::as_str).unwrap_or("?"), size(m)))
                .collect()
        })
        .unwrap_or_default();
    let names: Vec<&str> = v
        .get("tools")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|t| t.get("name").and_then(Value::as_str)).collect())
        .unwrap_or_default();
    println!(
        "   model={model} max_tokens={} stream={} tool_choice={}",
        v.get("max_tokens").map(|x| x.to_string()).unwrap_or_else(|| "-".into()),
        v.get("stream").map(|x| x.to_string()).unwrap_or_else(|| "-".into()),
        v.get("tool_choice").map(|x| x.to_string()).unwrap_or_else(|| "-".into()),
    );
    println!("   system blocks (bytes): [{}]", sys.join(", "));
    println!("   messages: [{}]", roles.join(", "));
    println!("   tools ({}): {}", names.len(), names.join(", "));
}

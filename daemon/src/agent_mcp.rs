//! The optional asale MCP server that a buy switch can add to a coding agent.
//!
//! Codex, Claude Code and opencode only offer their built-in web search and image generation
//! when signed in to their vendor; bought through asale they lose them. The gateway's
//! `/v1/mcp` gives them `web_search`, `web_fetch` and `generate_image` back, billed to the
//! same consumer key. The user chooses whether to add it when switching buying on.
//!
//! The entry is named `asale` and points at the gateway directly (the local proxy only
//! forwards model traffic). Removal only ever touches an `asale` entry whose URL is ours, so a
//! server of the same name the user set up themselves is left alone.

use crate::tool_config::{primary_config_path, write_atomic};
use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::path::PathBuf;

const NAME: &str = "asale";
/// Image generation can take minutes; Codex's default tool timeout is one.
const CODEX_TOOL_TIMEOUT_SECS: i64 = 300;

/// The tools that can take the server.
pub fn supported(tool: &str) -> bool {
    matches!(tool, "claude" | "codex" | "opencode")
}

pub fn url(gateway: &str) -> String {
    format!("{}/v1/mcp", gateway.trim_end_matches('/'))
}

/// The file the entry lives in. Claude Code keeps user-scoped MCP servers in `~/.claude.json`,
/// not in the `settings.json` the buy switch writes.
fn path(tool: &str) -> PathBuf {
    match tool {
        "claude" => crate::state::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".claude.json"),
        _ => primary_config_path(tool),
    }
}

/// Whether `tool` has our entry right now.
pub fn present(tool: &str, gateway: &str) -> bool {
    if !supported(tool) {
        return false;
    }
    let raw = std::fs::read_to_string(path(tool)).unwrap_or_default();
    match tool {
        "codex" => codex_url(&raw).as_deref() == Some(url(gateway).as_str()),
        _ => json_url(tool, &raw).as_deref() == Some(url(gateway).as_str()),
    }
}

/// Add (or re-key) the entry.
pub fn add(tool: &str, gateway: &str, key: &str) -> Result<()> {
    anyhow::ensure!(supported(tool), "{tool} does not take MCP servers from asale");
    let path = path(tool);
    let raw = std::fs::read_to_string(&path).unwrap_or_default();
    let next = match tool {
        "codex" => codex_put(&raw, &url(gateway), key)?,
        _ => json_put(tool, &raw, &url(gateway), key)?,
    };
    write_atomic(&path, &next).with_context(|| format!("write {}", path.display()))
}

/// Remove the entry if it is ours. A missing file or entry is not an error.
pub fn remove(tool: &str, gateway: &str) -> Result<()> {
    if !supported(tool) {
        return Ok(());
    }
    let path = path(tool);
    let Ok(raw) = std::fs::read_to_string(&path) else { return Ok(()) };
    let next = match tool {
        "codex" => codex_drop(&raw, &url(gateway)),
        _ => json_drop(tool, &raw, &url(gateway)),
    };
    match next {
        Some(next) => write_atomic(&path, &next).with_context(|| format!("write {}", path.display())),
        None => Ok(()),
    }
}

// ── Codex: `[mcp_servers.asale]` in config.toml ──────────────────────────────

fn codex_url(raw: &str) -> Option<String> {
    let doc = raw.parse::<toml_edit::DocumentMut>().ok()?;
    doc.get("mcp_servers")?.get(NAME)?.get("url")?.as_str().map(str::to_string)
}

fn codex_put(raw: &str, url: &str, key: &str) -> Result<String> {
    let mut doc = raw.parse::<toml_edit::DocumentMut>().context("config.toml is not valid TOML")?;
    let servers = doc.entry("mcp_servers").or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
    let servers = servers.as_table_mut().context("mcp_servers in config.toml is not a table")?;
    servers.set_implicit(true);
    let mut entry = toml_edit::Table::new();
    entry["url"] = toml_edit::value(url);
    let mut headers = toml_edit::InlineTable::new();
    headers.insert("Authorization", format!("Bearer {key}").into());
    entry["http_headers"] = toml_edit::value(headers);
    entry["tool_timeout_sec"] = toml_edit::value(CODEX_TOOL_TIMEOUT_SECS);
    servers.insert(NAME, toml_edit::Item::Table(entry));
    Ok(doc.to_string())
}

fn codex_drop(raw: &str, url: &str) -> Option<String> {
    if codex_url(raw).as_deref() != Some(url) {
        return None;
    }
    let mut doc = raw.parse::<toml_edit::DocumentMut>().ok()?;
    let servers = doc.get_mut("mcp_servers")?.as_table_mut()?;
    servers.remove(NAME);
    if servers.is_empty() {
        doc.remove("mcp_servers");
    }
    Some(doc.to_string())
}

// ── Claude Code (`mcpServers` in ~/.claude.json) and opencode (`mcp`) ────────

fn json_key(tool: &str) -> &'static str {
    if tool == "opencode" { "mcp" } else { "mcpServers" }
}

fn json_url(tool: &str, raw: &str) -> Option<String> {
    let root: Value = serde_json::from_str(raw).ok()?;
    root.get(json_key(tool))?.get(NAME)?.get("url")?.as_str().map(str::to_string)
}

fn json_put(tool: &str, raw: &str, url: &str, key: &str) -> Result<String> {
    // Like the buy switch itself, never rewrite a file whose comments would be lost.
    let mut root = if raw.trim().is_empty() {
        Map::new()
    } else {
        serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .context("the config is not plain JSON; asale will not rewrite a config whose comments it would drop")?
    };
    let entry = match tool {
        "opencode" => json!({ "type": "remote", "url": url, "headers": { "Authorization": format!("Bearer {key}") }, "enabled": true }),
        _ => json!({ "type": "http", "url": url, "headers": { "Authorization": format!("Bearer {key}") } }),
    };
    let servers = root.entry(json_key(tool)).or_insert_with(|| Value::Object(Map::new()));
    if !servers.is_object() {
        *servers = Value::Object(Map::new());
    }
    servers.as_object_mut().unwrap().insert(NAME.into(), entry);
    Ok(serde_json::to_string_pretty(&Value::Object(root))?)
}

fn json_drop(tool: &str, raw: &str, url: &str) -> Option<String> {
    if json_url(tool, raw).as_deref() != Some(url) {
        return None;
    }
    let mut root: Value = serde_json::from_str(raw).ok()?;
    let obj = root.as_object_mut()?;
    let servers = obj.get_mut(json_key(tool))?.as_object_mut()?;
    servers.remove(NAME);
    if servers.is_empty() {
        obj.remove(json_key(tool));
    }
    serde_json::to_string_pretty(&root).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GW: &str = "https://gw.asale.ai";

    #[test]
    fn codex_entry_is_added_rekeyed_and_only_ours_removed() {
        let raw = "model_provider = \"asale\"\n\n[mcp_servers.docs]\nurl = \"https://docs.example/mcp\"\n";
        let added = codex_put(raw, &url(GW), "sk-asale-1").unwrap();
        assert_eq!(codex_url(&added).as_deref(), Some("https://gw.asale.ai/v1/mcp"));
        assert!(added.contains("[mcp_servers.asale]"));
        assert!(added.contains("tool_timeout_sec = 300"));
        assert!(added.contains("[mcp_servers.docs]"));
        let rekeyed = codex_put(&added, &url(GW), "sk-asale-2").unwrap();
        assert!(rekeyed.contains("Bearer sk-asale-2") && !rekeyed.contains("sk-asale-1"));
        let dropped = codex_drop(&rekeyed, &url(GW)).unwrap();
        assert_eq!(dropped, raw);
        // Somebody else's `asale` server stays.
        let theirs = "[mcp_servers.asale]\nurl = \"http://localhost:1/mcp\"\n";
        assert!(codex_drop(theirs, &url(GW)).is_none());
        assert!(codex_drop("", &url(GW)).is_none());
    }

    #[test]
    fn json_entries_follow_each_tool_format() {
        let raw = r#"{"numStartups": 3, "mcpServers": {"docs": {"type": "http", "url": "https://docs.example/mcp"}}}"#;
        let added = json_put("claude", raw, &url(GW), "sk-asale-1").unwrap();
        let v: Value = serde_json::from_str(&added).unwrap();
        assert_eq!(v["mcpServers"]["asale"], json!({ "type": "http", "url": "https://gw.asale.ai/v1/mcp", "headers": { "Authorization": "Bearer sk-asale-1" } }));
        assert_eq!(v["numStartups"], 3);
        let dropped: Value = serde_json::from_str(&json_drop("claude", &added, &url(GW)).unwrap()).unwrap();
        assert_eq!(dropped, serde_json::from_str::<Value>(raw).unwrap());

        let added = json_put("opencode", "", &url(GW), "k").unwrap();
        let v: Value = serde_json::from_str(&added).unwrap();
        assert_eq!(v["mcp"]["asale"]["type"], "remote");
        let dropped: Value = serde_json::from_str(&json_drop("opencode", &added, &url(GW)).unwrap()).unwrap();
        assert_eq!(dropped, json!({}));

        assert!(json_put("opencode", "{ // comment\n}", &url(GW), "k").is_err());
        assert!(json_drop("claude", r#"{"mcpServers":{"asale":{"url":"http://other"}}}"#, &url(GW)).is_none());
    }
}

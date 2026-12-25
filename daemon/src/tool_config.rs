//! Buy-side config switching for the AI CLIs installed on this machine
//! (flow §4/§6), for the tools in `TOOLS` below.
//!
//! Turning "buy" on for a tool rewrites that tool's own config so it talks to
//! the asale local proxy instead of the vendor endpoint; turning it off restores
//! the original files verbatim. Each tool keeps its own files, so the
//! switches are fully independent:
//!
//!   claude   → `~/.claude/settings.json`  (`env.ANTHROPIC_BASE_URL` / `…_AUTH_TOKEN`)
//!   claude-desktop
//!            → the Claude *desktop app*, which reads none of the above: it
//!              composes its Code sessions' environment itself and forces its
//!              own `ANTHROPIC_BASE_URL`. Its third-party ("3p") deployment
//!              mode is the way in — a config profile under its own user-data
//!              directory, four files, see `apply_claude_desktop`.
//!   codex    → `~/.codex/config.toml` (`model_provider` + `[model_providers.asale]`
//!              + `model` + `model_catalog_json`). Login stays in auth.json.
//!   kimi     → `~/.kimi/config.toml` (custom provider and default model)
//!   kimi-desktop → `<KIMI_CODE_HOME>/config.toml` (desktop provider and model)
//!   antigravity → CLI settings and shell integration
//!   openclaw → `~/.openclaw/openclaw.json`
//!   hermes   → `<hermes_home()>/config.yaml` — the one tool not under a
//!              `~/.<tool>` dot-directory; see `hermes_home` for why.
//!   dsh      → `<dsh_home()>/settings.yaml` (a `llm-pi-ai` provider route) and
//!              `<dsh_home()>/.credentials.yaml` (the route's key). The only
//!              tool that keeps its endpoint and its secret in *different*
//!              files — see `apply_dsh`.
//!
//! This is the *only* place asale writes into a vendor CLI's directory, and it
//! happens solely on the buy side. The sell side never reads or writes these
//! files — it keeps its own per-account credential copies (see `auth_store`), so
//! selling a subscription can never disturb the CLI you use locally.
//!
//! Writes are atomic (tmp + rename) and the untouched original of every file is
//! captured in a `Backup` before the first write, so a restore is byte-exact.
//! Everything here is blocking filesystem work — call it from `spawn_blocking`.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// The tools a buy switch can be turned on for.
pub const TOOLS: &[&str] =
    &["claude", "claude-desktop", "codex", "kimi", "kimi-desktop", "antigravity", "openclaw", "hermes", "opencode", "dsh"];

/// Display name for a tool id. Lowercase where the tool's own name is — asale
/// is not the one who decides how somebody else's product is spelled.
pub fn label(tool: &str) -> &'static str {
    match tool {
        "claude" => "Claude Code",
        "claude-desktop" => "Claude Desktop",
        "codex" => "Codex",
        "kimi" => "Kimi Code CLI",
        "kimi-desktop" => "Kimi Code Desktop",
        "gemini" => "Gemini CLI",
        "antigravity" => "Antigravity CLI",
        "antigravity-desktop" => "Antigravity Desktop",
        "openclaw" => "OpenClaw",
        "hermes" => "Hermes",
        "opencode" => "opencode",
        "dsh" => "DeepSeek Harness",
        _ => "unknown",
    }
}

/// Reject unknown ids at the API boundary.
pub fn known(tool: &str) -> bool {
    TOOLS.contains(&tool)
}

/// Which locally installed CLI a proxied request came from.
///
/// Two ways, in priority order:
///
///   1. An explicit `/{tool}/…` prefix in the path. This is the only thing that
///      can tell two tools apart at all, and it exists because the dialect
///      cannot: OpenClaw speaks whichever wire format it is configured for, so
///      an OpenClaw request is byte-identical to a Claude Code or Codex one.
///      Inferring the tool from the dialect would gate OpenClaw on *Codex's*
///      switch and hand it Codex's model selection.
///   2. Failing that, the dialect — which is what the three tools that predate
///      the prefix are still addressed by, so their configs keep working.
///
/// Lives here, beside [`TOOLS`], because it is the same knowledge: adding a
/// tool means adding it to both, and having them in one file is what makes that
/// obvious.
pub fn for_request_path(path: &str) -> Option<&'static str> {
    if let Some(tool) = tool_prefix_of(path) {
        return Some(tool);
    }
    if path.starts_with("/v1/messages") {
        Some("claude")
    } else if path.starts_with("/v1beta/") {
        Some("gemini")
    } else if path.starts_with("/v1/chat/completions")
        || path.starts_with("/v1/completions")
        || path.starts_with("/v1/responses")
    {
        Some("codex")
    } else {
        None
    }
}

/// The tool named by a leading `/{tool}/` path segment, if it names one.
fn tool_prefix_of(path: &str) -> Option<&'static str> {
    let (first, _) = path.trim_start_matches('/').split_once('/')?;
    TOOLS.iter().find(|t| **t == first).copied()
}

/// The path without its `/{tool}` addressing prefix — what the gateway (or a
/// vendor upstream) is actually asked for.
///
/// The prefix is how the request reached the right buy switch; past that point
/// it is noise, and forwarding it would turn `/openclaw/v1/chat/completions`
/// into a 404 at the other end.
pub fn strip_tool_prefix(path: &str) -> &str {
    match tool_prefix_of(path) {
        // `tool_prefix_of` matched the *first* segment and required a `/` after
        // it, so the prefix is exactly an optional leading slash plus the name,
        // and what remains always starts with `/`.
        Some(tool) => &path.strip_prefix('/').unwrap_or(path)[tool.len()..],
        None => path,
    }
}

// ── Claude Code env keys ───────────────────────────────────────────────────
const ANTHROPIC_BASE_URL: &str = "ANTHROPIC_BASE_URL";
const ANTHROPIC_AUTH_TOKEN: &str = "ANTHROPIC_AUTH_TOKEN";
/// Claude Code also honours ANTHROPIC_API_KEY; clear it so a stale key can't
/// shadow the token we set (cc-switch resolves the same ambiguity).
const ANTHROPIC_API_KEY: &str = "ANTHROPIC_API_KEY";

// ── Claude Desktop (third-party deployment profile) ────────────────────────
//
// Shapes verified against the app's own main bundle (`app.asar`), not docs:
// the settings resolver reads `<userData>/configLibrary/_meta.json`, takes
// `appliedId` (which must match its own UUID regex), and loads
// `<userData>/configLibrary/<appliedId>.json` as a *locally* managed config —
// the same keys an MDM profile would carry. `deploymentMode` in
// `claude_desktop_config.json` accepts only "3p" / "1p", and third-party mode
// runs out of a separate user-data directory (suffix `-3p`), which is why
// turning this switch on cannot disturb the Claude.ai login in the normal one.

/// Our profile's id. Permanent: `_meta.json` addresses a profile by it, so
/// changing it later would orphan the entry we wrote.
const CD_PROFILE_ID: &str = "a5a1e000-0000-4000-8000-000000000001";
/// The name shown for the profile inside the app.
const CD_PROFILE_NAME: &str = "asale";
const CD_MODE_KEY: &str = "deploymentMode";
const CD_FILE: &str = "claude_desktop_config.json";
const CD_LIBRARY_DIR: &str = "configLibrary";
const CD_META_FILE: &str = "_meta.json";

/// Versionless desktop role slots, filled in buy-selection order.
///
/// Not a cosmetic choice: the app validates every model id it is offered
/// against a role whitelist (`sonnet` / `opus` / `haiku` / `fable` / `mythos`)
/// *and* a vendor denylist (`gpt`, `gemini`, `deepseek`, `qwen`, `kimi`, `glm`,
/// `grok`, …). So a market
/// model never travels under its own name here: it is published under one of
/// these four slots with its real name as the menu label, and the proxy maps
/// the slot back before the request leaves this machine (see
/// `claude_desktop_alias`).
/// Keep versions out of these ids: Desktop uses them in its identity prompt,
/// and a carrier slot does not describe the bought model's version or vendor.
pub const CLAUDE_DESKTOP_ROLES: &[&str] =
    &["claude-sonnet", "claude-opus", "claude-haiku", "claude-fable"];

/// Existing Desktop sessions retain their original slot id after the profile
/// is regenerated. Keep those ids mapped to the same selection positions.
const CLAUDE_DESKTOP_LEGACY_ROLES: &[&str] =
    &["claude-sonnet-5", "claude-opus-4-8", "claude-haiku-4-5", "claude-fable-5"];

/// The market model a desktop role slot stands for, given a buy selection.
///
/// Slots are filled in selection order. A slot we never published still
/// resolves — to the first selected model — because the app asks for models of
/// its own accord (a new conversation's default, its title generation), and
/// such a request has to buy *something* rather than fail.
pub fn claude_desktop_alias(role: &str, models: &[String]) -> Option<String> {
    let idx = CLAUDE_DESKTOP_ROLES.iter().position(|r| *r == role)
        .or_else(|| CLAUDE_DESKTOP_LEGACY_ROLES.iter().position(|r| *r == role))?;
    models.get(idx).or_else(|| models.first()).cloned()
}


// ── DeepSeek Harness ───────────────────────────────────────────────────────
//
// Shapes taken from the harness' own generated config catalog and the provider
// guide (`docs/user/guide/providers.md`), which document `llm-pi-ai` as the
// route type for "a company gateway, self-hosted server, or provider absent
// from the installed catalog" — which is exactly what the asale proxy is.

/// Settings section owning custom provider routes.
const DSH_SECTION: &str = "llm-pi-ai";
/// Route id under `llm-pi-ai.providers`. Permanent by the harness' own rule:
/// sessions, model defaults and credential references all address a route by
/// this name, so renaming it later would orphan every one of them.
const DSH_ROUTE: &str = "asale";
/// Wire protocol declared for the route. The proxy serves OpenAI-compatible
/// chat completions under `/dsh/v1`, and a route the installed catalog does not
/// ship must name its protocol explicitly.
const DSH_API: &str = "openai-completions";
/// The credential *reference* written into settings. The harness never puts a
/// secret in `settings.yaml`; it stores one under this name in
/// `.credentials.yaml` and looks it up per request.
const DSH_KEY_ENV: &str = "ASALE_API_KEY";

// ── Gemini CLI env keys ────────────────────────────────────────────────────
const GEMINI_BASE_URL: &str = "GOOGLE_GEMINI_BASE_URL";
const GEMINI_API_KEY: &str = "GEMINI_API_KEY";
const GEMINI_MODEL: &str = "GEMINI_MODEL";

// ── Codex keys ─────────────────────────────────────────────────────────────
const CODEX_LOGIN: &str = "requires_openai_auth";
/// The `[model_providers.<id>]` entry asale owns. Named distinctly so a restore
/// can identify exactly what we added without guessing.
const CODEX_PROVIDER_ID: &str = "asale";
const CODEX_BEARER: &str = "experimental_bearer_token";
/// Codex ≥ 0.146 refuses to load a config that still says `wire_api = "chat"`
/// ("`wire_api = \"chat\"` is no longer supported"), and a config it refuses to
/// load takes the whole switch with it — the tool silently keeps using its
/// pre-switch settings. The gateway serves `/v1/responses` for exactly this.
const CODEX_WIRE_API: &str = "responses";
/// Which model Codex starts a conversation with.
const CODEX_MODEL: &str = "model";
/// Path to the model list Codex's picker offers (see `codex_catalog`).
const CODEX_CATALOG: &str = "model_catalog_json";

// ── OpenClaw keys ──────────────────────────────────────────────────────────
//
// Shapes taken from a real `~/.openclaw/openclaw.json`, not from the docs: a
// working provider entry there carries `baseUrl` / `api` / `models[]`, and the
// agent picks one with `agents.defaults.model.primary = "<provider>/<model>"`.
/// The `models.providers.<id>` entry asale owns, named so a restore can find
/// exactly what we added.
const OPENCLAW_PROVIDER_ID: &str = "asale";
/// `merge` keeps OpenClaw's built-in providers alongside ours; without it a
/// custom block can replace the whole set.
const OPENCLAW_MODELS_MODE: &str = "merge";
/// The wire format we ask OpenClaw to speak. `openai-completions` is the one
/// this machine's own provider entry is already using, so it is the shape
/// proven to work rather than the one only documented.
const OPENCLAW_API: &str = "openai-completions";

// ── opencode keys ──────────────────────────────────────────────────────────
//
// Shapes verified against opencode 1.18.14 itself, not the docs: a provider
// block written as below shows up in `opencode models`, and a real
// `opencode run` against a recording stub sent
// `POST {baseURL}/chat/completions` with `Authorization: Bearer {apiKey}` and
// the bare model key in the body. (Worth knowing, because opencode's tracker
// carries a report that `options` are dropped for custom providers — they are
// not, at this version.)
/// The `provider.<id>` entry asale owns, named so a restore finds exactly what
/// we added.
const OPENCODE_PROVIDER_ID: &str = "asale";
/// The adapter opencode loads for an ordinary OpenAI-compatible endpoint. Its
/// sibling `@ai-sdk/openai` is for `/v1/responses`, which the proxy does serve
/// — but under Codex's own dialect, not this tool's prefix.
const OPENCODE_NPM: &str = "@ai-sdk/openai-compatible";
/// Written on a file we may have created, so the user gets completion in their
/// editor. Tracked as ours: a file that is *only* this line is a husk we left,
/// not a config anybody wrote — see `strip_opencode`.
const OPENCODE_SCHEMA: &str = "https://opencode.ai/config.json";

// ── Hermes keys ────────────────────────────────────────────────────────────
//
// Shapes read from the repo's own `cli-config.yaml.example`, not the docs —
// which describe `auxiliary.compression.base_url`, a different (and wrong)
// section for this. Everything the primary model client needs lives under one
// top-level `model:` block.
/// The block the four keys below live in.
const HERMES_SECTION: &str = "model";
/// `custom` is Hermes' name for "any other OpenAI-compatible endpoint, see
/// base_url" — which is exactly what the local proxy is.
const HERMES_PROVIDER: &str = "provider";
const HERMES_PROVIDER_CUSTOM: &str = "custom";
const HERMES_BASE_URL: &str = "base_url";
const HERMES_API_KEY: &str = "api_key";
/// The model Hermes starts on. `default` and `model` are both accepted names;
/// we write the documented one.
const HERMES_MODEL: &str = "default";

fn home() -> PathBuf {
    crate::state::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// A tool's config directory (`~/.claude`, `~/.codex`, `~/.gemini`).
pub fn tool_dir(tool: &str) -> PathBuf {
    match tool {
        "claude" => home().join(".claude"),
        // The third-party directory: the one every file this switch writes
        // hangs off, bar the deployment-mode flag in the normal one.
        "claude-desktop" => claude_desktop_dirs().1,
        "codex" => home().join(".codex"),
        "kimi" => std::env::var_os("KIMI_SHARE_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".kimi")),
        "kimi-desktop" => std::env::var_os("KIMI_CODE_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".kimi-code")),
        "gemini" => home().join(".gemini"),
        "antigravity" => home().join(".gemini/antigravity-cli"),
        "openclaw" => home().join(".openclaw"),
        "hermes" => hermes_home(),
        "opencode" => opencode_config_dir(),
        "dsh" => dsh_home(),
        _ => home().join(".asale-unknown"),
    }
}

/// The Claude desktop app's two user-data directories: `(normal, third-party)`.
///
/// The `-3p` suffix is the app's own constant, and the split is the whole
/// reason this switch is safe to flip: third-party mode keeps its sessions,
/// cookies and identity in the second directory, so the Claude.ai login in the
/// first one survives untouched and is there again when the switch goes off.
fn claude_desktop_dirs() -> (PathBuf, PathBuf) {
    let parent = if cfg!(target_os = "macos") {
        home().join("Library").join("Application Support")
    } else if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| home().join("AppData").join("Local"))
    } else {
        // Linux: XDG, and only an absolute `XDG_CONFIG_HOME` — a relative one
        // would put the profile somewhere the app never looks.
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join(".config"))
    };
    (parent.join("Claude"), parent.join("Claude-3p"))
}

/// opencode's config directory.
///
/// XDG on *every* platform, Windows included: `opencode debug paths` on Windows
/// 11 answers `C:\Users\<u>\.config\opencode`, not `%APPDATA%\opencode` as the
/// per-OS table in the docs has it. Believing the docs here would have written a
/// config opencode never reads — the same bug [`hermes_home`] exists to
/// remember, on the same day of the week.
///
/// `XDG_CONFIG_HOME` still wins when it is set, because opencode honours it and
/// a machine that sets it means it.
fn opencode_config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| home().join(".config"))
        .join("opencode")
}

/// The file opencode will actually read.
///
/// It accepts two names, and `opencode.jsonc` **wins** when both are present —
/// verified by giving each a different `username` and asking `opencode debug
/// config` which one it got. opencode also writes an `opencode.jsonc` stub of
/// its own the first time it starts, so on any machine that has ever run it,
/// that is the live file.
///
/// Writing `opencode.json` beside it would therefore land a config opencode
/// reads second and ignores: a buy switch that reports success and changes
/// nothing. Hence: edit whichever file is already live, and when there is none,
/// create the name opencode itself would — so asale is never the one who
/// introduces a second file that shadows the other.
fn opencode_config_file() -> PathBuf {
    let d = opencode_config_dir();
    let jsonc = d.join("opencode.jsonc");
    if jsonc.is_file() {
        return jsonc;
    }
    let json = d.join("opencode.json");
    if json.is_file() {
        return json;
    }
    jsonc
}

/// DeepSeek Harness' home: `$DSH_HOME`, else `~/.dsh`.
///
/// Both files this tool owns hang off it, and the harness resolves it the same
/// way for each of them (`dsh-credentials-local`'s `dshHome` config documents
/// the same pair), so reading the variable once here keeps them from ever
/// disagreeing about which machine-local directory is the live one.
fn dsh_home() -> PathBuf {
    std::env::var_os("DSH_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| home().join(".dsh"))
}

/// Hermes' own home — the one tool that does not keep its config in a
/// dot-directory under `$HOME`.
///
/// `HERMES_HOME` is the answer when it is set: Hermes' installer writes it as a
/// *user* environment variable and the agent reads its config from there. But a
/// process that was already running when Hermes was installed does not have it
/// — the installer says as much ("restart your terminal") — and the
/// `~/.hermes` fallback in Hermes' own source is the POSIX default, not the
/// Windows one, where the installer's default is `%LOCALAPPDATA%\hermes`.
///
/// Taking the fallback literally is what made the buy switch write a config to
/// a directory Hermes would never look at, on the machine it was tested on.
/// So an existing config decides it before the default does.
fn hermes_home() -> PathBuf {
    if let Some(h) = std::env::var("HERMES_HOME")
        .ok()
        .map(|h| PathBuf::from(h.trim()))
        .filter(|p| !p.as_os_str().is_empty())
    {
        return h;
    }
    let dotted = home().join(".hermes");
    let local = std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("hermes"));
    for candidate in [Some(dotted.clone()), local].into_iter().flatten() {
        if candidate.join("config.yaml").is_file() {
            return candidate;
        }
    }
    // Nothing installed yet: the portable default, which is also where a
    // POSIX install puts it.
    dotted
}

/// Every file `apply` may rewrite, in write order.
pub fn config_paths(tool: &str) -> Vec<PathBuf> {
    let d = tool_dir(tool);
    match tool {
        "claude" => vec![d.join("settings.json")],
        // Four files, in write order: the deployment-mode flag in *both*
        // user-data directories (the app reads it from whichever it starts
        // in), then the profile and the index that points at it.
        "claude-desktop" => {
            let (normal, threep) = claude_desktop_dirs();
            vec![
                normal.join(CD_FILE),
                threep.join(CD_FILE),
                threep.join(CD_LIBRARY_DIR).join(CD_META_FILE),
                threep.join(CD_LIBRARY_DIR).join(format!("{CD_PROFILE_ID}.json")),
            ]
        }
        "codex" | "kimi" | "kimi-desktop" => vec![d.join("config.toml")],
        // Restore-only paths for installations enabled before retirement.
        "gemini" => vec![d.join(".env"), d.join("settings.json")],
        "antigravity" => antigravity_config_paths(),
        "openclaw" => vec![d.join("openclaw.json")],
        "hermes" => vec![d.join("config.yaml")],
        "opencode" => vec![opencode_config_file()],
        // Endpoint and secret live apart by the harness' own design: settings
        // hold only a *reference* to a credential, never the credential. Both
        // are ours to write, so both are backed up and both are restored.
        "dsh" => vec![d.join("settings.yaml"), d.join(".credentials.yaml")],
        _ => vec![],
    }
}

/// The file shown to the user as "the config we switch".
pub fn primary_config_path(tool: &str) -> PathBuf {
    config_paths(tool).into_iter().next().unwrap_or_else(|| tool_dir(tool))
}

/// Is this tool present on the machine? True if its config dir/file exists or
/// its binary is on PATH. Detection only — never mutates anything.
pub fn installed(tool: &str) -> bool {
    #[cfg(target_os = "macos")]
    if tool == "kimi-desktop" && desktop_bundle("Kimi Code").is_some() {
        return true;
    }
    #[cfg(windows)]
    if tool == "kimi-desktop" && std::env::var_os("APPDATA").is_some_and(|dir| {
        PathBuf::from(dir).join("Microsoft/Windows/Start Menu/Programs/Kimi Code.lnk").is_file()
    }) {
        return true;
    }
    if tool == "kimi" && binary_on_path(if cfg!(windows) { "kimi.exe" } else { "kimi" }) {
        return true;
    }
    // The desktop app is a GUI application, not a CLI: no binary on PATH, and
    // its third-party directory does not exist until this switch creates it.
    if tool == "antigravity-desktop" {
        return [
            Some(PathBuf::from("/Applications/Antigravity.app")),
            Some(home().join("Applications/Antigravity.app")),
            Some(home().join("Library/Application Support/Antigravity")),
            Some(home().join(".config/Antigravity")),
            std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("Antigravity")),
            std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Programs/Antigravity")),
        ].into_iter().flatten().any(|p| p.is_dir()) || binary_on_path("antigravity");
    }
    if tool == "claude-desktop" {
        return claude_desktop_installed();
    }
    if tool == "antigravity" {
        // Shell startup files exist even when the CLI has never been installed.
        return binary_on_path("agy") || home().join(".local/bin/agy").is_file()
            || home().join("AppData/Local/agy/bin/agy.exe").is_file();
    }
    #[cfg(target_os = "macos")]
    if tool == "codex" && (desktop_bundle("ChatGPT").is_some() || desktop_bundle("Codex").is_some()) {
        return true;
    }
    if tool_dir(tool).is_dir() || config_paths(tool).iter().any(|p| p.exists()) {
        return true;
    }
    binary_on_path(match tool {
        "claude" => "claude",
        "codex" => "codex",
        "antigravity" => "agy",
        "openclaw" => "openclaw",
        "hermes" => "hermes",
        "opencode" => "opencode",
        "dsh" => "dsh",
        _ => return false,
    })
}

/// Is Anthropic's Claude *desktop app* on this machine?
///
/// Not a tool a buy switch can be turned on for, and never will be: the app
/// composes the environment for its own Code sessions and hard-sets
/// `ANTHROPIC_BASE_URL` to its own API host (blanking `ANTHROPIC_AUTH_TOKEN`
/// and deleting any provider-routing variable it inherited) *after* everything
/// else, so the `~/.claude/settings.json` the `claude` switch rewrites has no
/// say over it. Pointing the app elsewhere is only possible through enterprise
/// managed configuration — an MDM plist / root-owned policy file, which also
/// flips the whole app into cookieless third-party mode.
///
/// Detected for one reason: a user with the app installed turns the Claude Code
/// switch on, sees "in effect", and then watches the desktop app keep billing
/// Anthropic. The Buy page says so rather than letting them find out from an
/// invoice.
pub fn claude_desktop_installed() -> bool {
    // The app's user-data directory (present once it has been run) and, on
    // macOS, the bundle itself — installed-but-never-started still counts.
    [
        Some(home().join("Library/Application Support/Claude")),
        Some(home().join(".config/Claude")),
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Claude")),
        Some(PathBuf::from("/Applications/Claude.app")),
        Some(home().join("Applications/Claude.app")),
    ]
    .into_iter()
    .flatten()
    .any(|p| p.is_dir())
}

#[cfg(target_os = "macos")]
pub fn desktop_bundle(name: &str) -> Option<PathBuf> {
    [PathBuf::from("/Applications"), home().join("Applications")].into_iter()
        .map(|dir| dir.join(format!("{name}.app")))
        .find(|bundle| {
            let resources = bundle.join("Contents/Resources");
            bundle.join("Contents/MacOS").join(name).is_file()
                && (name != "ChatGPT" || resources.join("codex-cli").exists() || resources.join("codex").exists())
        })
}

fn binary_on_path(name: &str) -> bool {
    let Ok(path) = std::env::var("PATH") else { return false };
    std::env::split_paths(&path).any(|dir| dir.join(name).is_file())
}

/// The upstream base URL this tool is currently pointed at, if any — the UI uses
/// it to show whether the switch is actually in effect.
pub fn current_base_url(tool: &str) -> Option<String> {
    match tool {
        "kimi" | "kimi-desktop" => {
            let doc = read_raw(&primary_config_path(tool))?.parse::<toml_edit::DocumentMut>().ok()?;
            let model = doc.get("default_model")?.as_str()?;
            let provider = doc.get("models")?.get(model)?.get("provider")?.as_str()?;
            doc.get("providers")?.get(provider)?.get("base_url")?.as_str().map(str::to_owned)
        }
        "claude" => read_json(&primary_config_path(tool))
            .get("env")?
            .get(ANTHROPIC_BASE_URL)?
            .as_str()
            .map(String::from),
        // The profile is the only file that names an endpoint; the other three
        // say which profile is live, not where it points.
        "claude-desktop" => read_json(&config_paths(tool)[3])
            .get("inferenceGatewayBaseUrl")?
            .as_str()
            .map(String::from),
        // Only our own route's endpoint. Another route being pointed elsewhere
        // is normal — the harness runs several at once — so the question here
        // is exclusively whether *ours* still names the proxy.
        "dsh" => {
            let raw = read_raw(&primary_config_path(tool))?;
            yaml_path_get(&raw, &[DSH_SECTION, "providers", DSH_ROUTE], "baseURL")
        }
        "antigravity" => {
            let raw = read_raw(&tool_dir(tool).join("asale-buy.json"))?;
            serde_json::from_str::<Value>(&raw).ok()?.get("base_url")?.as_str().map(str::to_owned)
        }
        "codex" => {
            let raw = read_raw(&primary_config_path(tool))?;
            let doc = raw.parse::<toml_edit::DocumentMut>().ok()?;
            // Only the *active* provider counts; a stale inactive block must not
            // make the UI claim the switch is in effect.
            let active = doc.get("model_provider")?.as_str()?.to_string();
            doc.get("model_providers")?
                .get(&active)?
                .get("base_url")?
                .as_str()
                .map(String::from)
        }
        // A file Hermes cannot parse is one it ignores entirely, so whatever
        // `base_url` says in it, the agent is not pointed anywhere. Reading the
        // text and believing it is how the switch came to report "in effect"
        // over a config that had been falling back to defaults for days.
        "hermes" => {
            let raw = read_raw(&primary_config_path(tool))?;
            yaml_is_editable(&raw).then(|| yaml_block_get(&raw, HERMES_SECTION, HERMES_BASE_URL))?
        }
        "openclaw" => {
            let v = read_json(&primary_config_path(tool));
            // Same rule as Codex: only the provider the agent actually starts
            // on counts, so a leftover inactive block cannot make the UI claim
            // the switch is in effect. `primary` is "<provider>/<model>".
            let primary = v.get("agents")?.get("defaults")?.get("model")?.get("primary")?.as_str()?;
            let active = primary.split_once('/').map(|(p, _)| p).unwrap_or(primary);
            v.get("models")?
                .get("providers")?
                .get(active)?
                .get("baseUrl")?
                .as_str()
                .map(String::from)
        }
        // Same rule again: the top-level `model` is what opencode starts on, so
        // it decides which provider block is the live one. A leftover `asale`
        // block the user has since stopped selecting is not "in effect".
        //
        // No `model` key at all is a different case, and the one `apply` itself
        // produces: it only writes `model` once a model has been picked, so a
        // switch turned on before any selection left a config that named no
        // provider — which this read then reported as "not pointed at us", i.e.
        // as drift, over a file holding exactly what asale had just written.
        // `reconcile_configs` rewrote it on every poll and the page showed a
        // warning blaming another program, which no amount of re-applying could
        // clear. Falling back to our own block cannot resurrect a stale one:
        // `strip_opencode` deletes the block outright when the switch goes off.
        "opencode" => {
            let v = read_json(&primary_config_path(tool));
            let active = match v.get("model").and_then(Value::as_str) {
                Some(model) => model.split_once('/').map(|(p, _)| p).unwrap_or(model),
                None => OPENCODE_PROVIDER_ID,
            };
            v.get("provider")?
                .get(active)?
                .get("options")?
                .get("baseURL")?
                .as_str()
                .map(String::from)
        }
        _ => None,
    }
}

/// Can asale rewrite this tool's config as it stands?
///
/// Only Hermes ever answers no: it ignores a config file it cannot parse, so
/// writing the buy settings into a broken one would report success and change
/// nothing (see [`apply_hermes`], which keeps the same check as its backstop).
///
/// It lives here, beside the rule it asks about, for the reason the rest of
/// this module does — a caller that restated the condition is what once made
/// OpenClaw and Hermes report "not in effect" over configs that were fine. The
/// switch asks *before* applying only so it can explain the refusal in the
/// user's own language; `apply`'s own error text is English prose.
pub fn config_is_writable(tool: &str) -> bool {
    match tool {
        // A file that is not there yet is one `apply` will create.
        "hermes" => read_raw(&primary_config_path(tool)).is_none_or(|raw| yaml_is_editable(&raw)),
        _ => true,
    }
}

/// The exact base URL `tool`'s config should hold while it is buying.
///
/// Each tool addresses the proxy differently: Claude Code and Gemini CLI take
/// its origin, Codex the `/v1` root under it, and anything added since is
/// addressed under its own `/{tool}` prefix — which is what lets the proxy tell
/// tools apart when their dialects cannot (see [`for_request_path`]).
pub fn proxy_base_for(tool: &str) -> String {
    let base = proxy_base();
    match tool {
        "codex" => format!("{base}/v1"),
        "openclaw" | "hermes" | "opencode" | "dsh" | "kimi" | "kimi-desktop" => format!("{base}/{tool}/v1"),
        // The app appends `/v1/models` and `/v1/messages` to the gateway base
        // URL itself, so this one stops at the tool prefix.
        "claude-desktop" | "antigravity" => format!("{base}/{tool}"),
        _ => base,
    }
}

/// The local proxy's origin — the base URL a bought-through tool is pointed at.
///
/// Read from the same environment `ClientConfig` does, so code holding only the
/// store can ask what a tool's config should say without the whole config being
/// threaded down to it.
pub fn proxy_base() -> String {
    format!("http://127.0.0.1:{}", asale_client_core::config::ClientConfig::default().proxy_port)
}

/// Is this tool's live config actually pointed at our own local proxy? Codex
/// addresses the proxy's `/v1` root, the others its origin.
pub fn points_at_proxy(tool: &str) -> bool {
    let base = proxy_base();
    let expected = proxy_base_for(tool);
    let endpoint_is_ours =
        current_base_url(tool).is_some_and(|b| b == expected || b == base || b == format!("{base}/v1"));
    // The desktop app takes three more things to actually *use* that endpoint:
    // third-party mode in both directories, and our profile named as the
    // applied one. Leaving them out of this answer is what would let the page
    // report "in effect" for an app that had been switched back to its normal
    // mode — and would stop the reconcile loop from putting it back.
    if tool == "claude-desktop" {
        let paths = config_paths(tool);
        let in_3p = paths[..2]
            .iter()
            .all(|p| read_json(p).get(CD_MODE_KEY).and_then(Value::as_str) == Some("3p"));
        let applied = read_json(&paths[2]).get("appliedId").and_then(Value::as_str)
            == Some(CD_PROFILE_ID);
        return endpoint_is_ours && in_3p && applied;
    }
    if tool == "antigravity" {
        let paths = antigravity_config_paths();
        return endpoint_is_ours
            && read_json(&paths[1]).get("modelProvider").and_then(Value::as_str) == Some("gemini")
            && (cfg!(windows) || paths[2].is_file())
            && paths[if cfg!(windows) { 2 } else { 3 }..].iter().all(|p| read_raw(p).is_some_and(|raw| raw.contains(AGY_BLOCK_START)));
    }
    endpoint_is_ours
}

/// Does this tool's config have to be re-applied before it will work?
///
/// Drift off the proxy is the usual reason. Codex has a second one: the model
/// catalog we generate is a snapshot of an unversioned schema, and a Codex
/// upgrade that adds a field to it takes *every* Codex command down until the
/// catalog is rebuilt (see `codex_catalog::matches_installed_codex`).
pub fn needs_reapply(tool: &str) -> bool {
    !points_at_proxy(tool)
        || (tool == "codex" && (!crate::codex_catalog::matches_installed_codex() || !codex_provider_current()))

}

/// Match the selection against the catalog Codex will actually read.
pub fn codex_models_match(models: &[String]) -> bool {
    let doc = read_raw(&primary_config_path("codex"))
        .and_then(|raw| raw.parse::<toml_edit::DocumentMut>().ok());
    let configured = doc.as_ref().and_then(|doc| doc.get(CODEX_CATALOG))
        .and_then(toml_edit::Item::as_str);
    crate::codex_catalog::selection_matches(models, configured)
}

/// Direct callers without a cached catalog can still publish native roles.
fn desktop_menu(models: &[String]) -> Value {
    let count = if models.is_empty() { CLAUDE_DESKTOP_ROLES.len() } else { models.len() };
    Value::Array(CLAUDE_DESKTOP_ROLES.iter().take(count).enumerate().map(|(i, role)| {
        let label = models.get(i).map(String::as_str).unwrap_or(role);
        serde_json::json!({"name": role, "labelOverride": label})
    }).collect())
}

/// A catalog update can change automatic defaults while the endpoint and
/// deployment mode stay the same. Republish the menu when its slots differ.
pub fn claude_desktop_models_match(models: &[String]) -> bool {
    let profile = read_json(&config_paths("claude-desktop")[3]);
    profile.get("inferenceModels") == Some(&desktop_menu(models))
}

// Requiring sign-in with an expired token can block startup before the
// provider gets a request. The provider bearer handles inference either way.
fn codex_signed_in() -> bool {
    let auth = read_json(&tool_dir("codex").join("auth.json"));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_secs();
    auth.pointer("/tokens/access_token").and_then(Value::as_str)
        .and_then(asale_client_core::cli_import::jwt_claims)
        .and_then(|claims| claims["exp"].as_u64())
        .is_some_and(|exp| exp > now)
}

/// Configs written before the provider carried its own bearer 401 on Codex
/// >= 0.153 while still pointing at the proxy; this makes them reapply.
fn codex_provider_current() -> bool {
    read_raw(&primary_config_path("codex"))
        .and_then(|raw| raw.parse::<toml_edit::DocumentMut>().ok())
        .and_then(|doc| {
            let provider = doc.get("model_providers")?.get(CODEX_PROVIDER_ID)?;
            let login = provider.get(CODEX_LOGIN).and_then(|v| v.as_bool()).unwrap_or(false);
            Some(!provider.get(CODEX_BEARER)?.as_str()?.is_empty() && login == codex_signed_in())
        })
        .unwrap_or(false)
}

/// Is this tool buying right now?
///
/// Either half is enough. The stored switch is what the user asked for; a
/// config whose base URL already names our proxy is what the tool is actually
/// doing, which still holds when the switch record was lost or was written by
/// an older build.
///
/// This is the sell side's exclusion rule: an account synced out of a tool's
/// own directory (`origin = "import"`) is not this device's to sell while that
/// tool is spending through the market. See `commands::accounts::list_accounts`,
/// `publisher::rebuild_pool` and `auth_store::resync`, which all ask it — the
/// list, the pool and the manifest have to agree, or an account would be hidden
/// from the user while still serving traffic.
///
/// The one function here that is not blocking: it needs the store, and every
/// caller is already async. The filesystem half goes to `spawn_blocking`.
pub async fn is_buying(store: &asale_client_core::store::LocalStore, tool: &str) -> bool {
    if !known(tool) {
        return false;
    }
    if store.buy_tool(tool).await.map(|r| r.enabled).unwrap_or(false) {
        return true;
    }
    let t = tool.to_string();
    tokio::task::spawn_blocking(move || points_at_proxy(&t)).await.unwrap_or(false)
}

/// Which of `providers` are buying, deduplicated.
///
/// The set form exists because [`is_buying`] may read a config file off disk,
/// and the pool rebuild runs on every status poll: asking once per rebuild
/// keeps that at one read per tool instead of one per account row.
pub async fn buying_set<'a>(
    store: &asale_client_core::store::LocalStore,
    providers: impl Iterator<Item = &'a str>,
) -> std::collections::HashSet<String> {
    let mut asked: Vec<&str> = Vec::new();
    let mut buying = std::collections::HashSet::new();
    for p in providers.filter(|p| known(p)) {
        if asked.contains(&p) {
            continue;
        }
        asked.push(p);
        if is_buying(store, p).await {
            buying.insert(p.to_string());
        }
    }
    buying
}

// ── Backup / restore ───────────────────────────────────────────────────────

/// The pre-switch content of one file. `raw: None` means the file did not exist.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileBackup {
    pub path: String,
    pub raw: Option<String>,
}

/// A verbatim snapshot of every file `apply` rewrote, for an exact restore.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Backup {
    pub tool: String,
    pub files: Vec<FileBackup>,
}

impl Backup {
    /// True when at least one of the tool's files already existed.
    pub fn had_existing(&self) -> bool {
        self.files.iter().any(|f| f.raw.is_some())
    }
}

fn read_raw(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn read_json(path: &Path) -> Value {
    read_raw(path)
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| Value::Object(Map::new()))
}

/// Atomically write `body` to `path` (tmp + rename), creating the parent dir.
///
/// Also used by the refresh loop, which writes a rotated token back into the
/// CLI's own credential file — same requirement, same permissions.
pub(crate) fn write_atomic(path: &Path, body: &str) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("config");
    let tmp = dir.join(format!("{name}.asale-tmp-{}", std::process::id()));
    std::fs::write(&tmp, body).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("rename into {}", path.display()))?;
    #[cfg(unix)]
    {
        // These files hold a bearer token — keep them owner-only.
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Snapshot every file this tool's `apply` touches, before touching any of them.
fn snapshot(tool: &str) -> Backup {
    Backup {
        tool: tool.to_string(),
        files: config_paths(tool)
            .into_iter()
            .map(|p| FileBackup { path: p.to_string_lossy().to_string(), raw: read_raw(&p) })
            .collect(),
    }
}

/// Point `tool` at `base_url`, authenticating with `token`, preserving every
/// other setting the user had. Returns the pristine originals for a later
/// restore. Idempotent: re-applying only rewrites the keys asale owns.
///
/// `models` is the tool's buy selection (market model ids, empty = any).
/// Publish it to tools with model catalogs, and set the startup model and
/// family aliases for Claude Code so their defaults agree with it.
pub fn apply(tool: &str, base_url: &str, token: &str, models: &[String]) -> Result<Backup> {
    anyhow::ensure!(known(tool), "unknown tool: {tool}");
    let backup = snapshot(tool);

    // Best-effort copy alongside the tool's own files, for the user.
    for f in &backup.files {
        if let Some(raw) = &f.raw {
            let backups = tool_dir(tool).join("backups");
            if std::fs::create_dir_all(&backups).is_ok() {
                let name = Path::new(&f.path).file_name().and_then(|n| n.to_str()).unwrap_or("config");
                let _ = write_atomic(&backups.join(format!("{name}.asale-pre-buy")), raw);
            }
        }
    }

    match tool {
        "claude" => apply_claude(base_url, token, models)?,
        "claude-desktop" => apply_claude_desktop(token, models)?,
        "codex" => apply_codex(base_url, token, models)?,
        "kimi" | "kimi-desktop" => apply_kimi(tool, token, models)?,
        "antigravity" => {
            if let Err(error) = apply_antigravity(token, models) {
                // A failed profile write must not leave API-key mode half enabled.
                for f in &backup.files {
                    let path = Path::new(&f.path);
                    if let Some(raw) = &f.raw { let _ = write_atomic(path, raw); }
                    else { let _ = std::fs::remove_file(path); }
                }
                return Err(error);
            }
        },
        "openclaw" => apply_openclaw(token, models)?,
        "hermes" => apply_hermes(token, models)?,
        "opencode" => apply_opencode(token, models)?,
        "dsh" => apply_dsh(token, models)?,
        _ => unreachable!("known() checked above"),
    }
    Ok(backup)
}

/// Restore the tool's config to its pre-switch state.
///   - file existed → written back byte-for-byte.
///   - file did not exist → strip the keys asale injected; if nothing
///     meaningful remains, remove the file so the machine looks untouched.
///     (Stripping rather than deleting outright matters when the user added
///     their own settings while the switch was on.)
pub fn restore(tool: &str, backup: &Backup) -> Result<()> {
    anyhow::ensure!(known(tool) || tool == "gemini", "unknown tool: {tool}");
    for f in &backup.files {
        let path = PathBuf::from(&f.path);
        // Older backups include auth.json. Never roll back a refreshed login.
        if tool == "codex" && path.ends_with("auth.json") { continue; }
        if tool == "antigravity" && path != tool_dir(tool).join("asale-buy.json")
            && path != tool_dir(tool).join("asale-env.sh") {
            restore_antigravity_user_file(&path, f.raw.as_deref())?;
            continue;
        }
        match &f.raw {
            Some(raw) => write_atomic(&path, raw)?,
            None => strip_ours(tool, &path)?,
        }
    }
    // The generated catalog lives outside the tool's own files, so restoring
    // those verbatim would otherwise leave it behind.
    if tool == "codex" {
        crate::codex_catalog::remove();
    }
    Ok(())
}

/// Restore when no backup was recorded (e.g. the switch was applied by an older
/// build, or the setting was lost): strip asale's keys from whatever is there.
pub fn strip_all(tool: &str) -> Result<()> {
    anyhow::ensure!(known(tool) || tool == "gemini", "unknown tool: {tool}");
    for path in config_paths(tool) {
        strip_ours(tool, &path)?;
    }
    if tool == "codex" {
        crate::codex_catalog::remove();
    }
    Ok(())
}

// ── Claude Code ────────────────────────────────────────────────────────────

fn apply_claude(base_url: &str, token: &str, models: &[String]) -> Result<()> {
    let path = primary_config_path("claude");
    let mut obj = read_json(&path).as_object().cloned().unwrap_or_default();
    let env = obj.entry("env".to_string()).or_insert_with(|| Value::Object(Map::new()));
    if !env.is_object() {
        *env = Value::Object(Map::new());
    }
    let env_obj = env.as_object_mut().expect("just ensured object");
    env_obj.insert(ANTHROPIC_BASE_URL.to_string(), Value::String(base_url.to_string()));
    env_obj.insert(ANTHROPIC_AUTH_TOKEN.to_string(), Value::String(token.to_string()));
    env_obj.remove(ANTHROPIC_API_KEY);
    for (family, key) in [
        ("sonnet", "ANTHROPIC_DEFAULT_SONNET_MODEL"),
        ("opus", "ANTHROPIC_DEFAULT_OPUS_MODEL"),
        ("haiku", "ANTHROPIC_DEFAULT_HAIKU_MODEL"),
        ("fable", "ANTHROPIC_DEFAULT_FABLE_MODEL"),
    ] {
        if let Some(model) = models.iter().find(|m| m.rsplit('/').next().unwrap_or(m)
            .starts_with(&format!("claude-{family}-"))).or_else(|| models.first()) {
            env_obj.insert(key.into(), json!(model));
        } else {
            env_obj.remove(key);
        }
    }
    if let Some(model) = models.first() {
        env_obj.insert("ANTHROPIC_MODEL".into(), json!(model));
    } else {
        env_obj.remove("ANTHROPIC_MODEL");
    }
    write_atomic(&path, &serde_json::to_string_pretty(&Value::Object(obj))?)
}

// ── Claude Desktop ─────────────────────────────────────────────────────────

/// Put the desktop app into its third-party deployment mode, pointed at our
/// proxy.
///
/// Four files (see [`config_paths`]): the deployment-mode flag in both
/// user-data directories, the gateway profile, and the index naming it as the
/// applied one. Written in that order, each atomically, each snapshotted
/// beforehand by [`apply`] — and every other key in those files is preserved,
/// because the app keeps unrelated settings in them.
///
/// `base_url` is not a parameter for the same reason as OpenClaw's: the app is
/// addressed under its own `/{tool}` prefix, which [`proxy_base_for`] owns.
fn apply_claude_desktop(token: &str, models: &[String]) -> Result<()> {
    let paths = config_paths("claude-desktop");

    let mut profile = Map::new();
    profile.insert("inferenceProvider".into(), Value::String("gateway".into()));
    profile.insert(
        "inferenceGatewayBaseUrl".into(),
        Value::String(proxy_base_for("claude-desktop")),
    );
    profile.insert("inferenceGatewayAuthScheme".into(), Value::String("bearer".into()));
    profile.insert("inferenceGatewayApiKey".into(), Value::String(token.to_string()));
    // Keep the app from offering a Claude.ai sign-in while it is buying: taking
    // that offer leaves third-party mode, which would look like the switch
    // silently stopped working. Switching back is this switch's job, and
    // turning it off restores the chooser with everything else.
    profile.insert("disableDeploymentModeChooser".into(), Value::Bool(true));
    profile.insert("inferenceModels".into(), desktop_menu(models));
    // Model changes and proxy repairs rebuild this profile while buying stays on.
    if let Some(servers) = read_json(&paths[3]).get("managedMcpServers") {
        profile.insert("managedMcpServers".into(), servers.clone());
    }

    // The two mode files and the index belong to the app, not to us: they carry
    // its own settings and anybody else's profiles. A file we cannot parse is
    // therefore a file we must not rewrite — `read_json` would hand us an empty
    // object and the write would take the user's settings with it.
    for path in [&paths[0], &paths[1], &paths[2]] {
        anyhow::ensure!(
            json_is_editable(path),
            "{} is not valid JSON — rewriting it would discard whatever the Claude desktop app \
             keeps in it. Fix the file and switch buying on again.",
            path.display()
        );
    }

    for path in &paths[..2] {
        let mut obj = read_json(path).as_object().cloned().unwrap_or_default();
        obj.insert(CD_MODE_KEY.into(), Value::String("3p".into()));
        write_atomic(path, &serde_json::to_string_pretty(&Value::Object(obj))?)?;
    }
    write_atomic(&paths[3], &serde_json::to_string_pretty(&Value::Object(profile))?)?;
    write_atomic(&paths[2], &serde_json::to_string_pretty(&cd_meta_with_us(&paths[2]))?)
}

/// Is this file one we can merge into — absent, or a JSON object?
///
/// A missing file is editable (we create it); anything present has to parse and
/// be an object, because every key we write goes beside the app's own.
fn json_is_editable(path: &Path) -> bool {
    match read_raw(path) {
        None => true,
        Some(raw) if raw.trim().is_empty() => true,
        Some(raw) => serde_json::from_str::<Value>(&raw).is_ok_and(|v| v.is_object()),
    }
}

/// The profile index with our entry applied, preserving anybody else's.
fn cd_meta_with_us(path: &Path) -> Value {
    let mut obj = read_json(path).as_object().cloned().unwrap_or_default();
    let mut entries = obj.get("entries").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    entries.retain(|e| e.get("id").and_then(Value::as_str) != Some(CD_PROFILE_ID));
    entries.push(json!({ "id": CD_PROFILE_ID, "name": CD_PROFILE_NAME }));
    obj.insert("entries".into(), Value::Array(entries));
    obj.insert("appliedId".into(), Value::String(CD_PROFILE_ID.into()));
    Value::Object(obj)
}

/// The profile index with our entry taken back out.
///
/// `appliedId` is only cleared when it still names *our* profile — a profile
/// somebody else applied in the meantime is theirs, and pointing the app at
/// nothing would be a worse answer than leaving it alone. When ours was the
/// applied one, the first remaining entry takes over, or the key goes.
fn strip_cd_meta(raw: &str) -> Option<String> {
    let mut obj = serde_json::from_str::<Value>(raw).ok()?.as_object()?.clone();
    let mut entries = obj.get("entries").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    entries.retain(|e| e.get("id").and_then(Value::as_str) != Some(CD_PROFILE_ID));
    let ours_applied =
        obj.get("appliedId").and_then(Value::as_str) == Some(CD_PROFILE_ID);
    if ours_applied {
        match entries.iter().find_map(|e| e.get("id").and_then(Value::as_str)) {
            Some(next) => obj.insert("appliedId".into(), Value::String(next.to_string())),
            None => obj.remove("appliedId"),
        };
    }
    if entries.is_empty() {
        obj.remove("entries");
    } else {
        obj.insert("entries".into(), Value::Array(entries));
    }
    (!obj.is_empty()).then(|| serde_json::to_string_pretty(&Value::Object(obj)).unwrap_or_default())
}

// ── Codex ──────────────────────────────────────────────────────────────────

fn apply_codex(base_url: &str, token: &str, models: &[String]) -> Result<()> {
    let config_path = &primary_config_path("codex");

    // config.toml — format-preserving edit so the user's comments/layout survive.
    let raw = read_raw(config_path).unwrap_or_default();
    let mut doc = raw
        .parse::<toml_edit::DocumentMut>()
        .with_context(|| format!("{} is not valid TOML", config_path.display()))?;
    doc["model_provider"] = toml_edit::value(CODEX_PROVIDER_ID);
    let providers = doc
        .entry("model_providers")
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
    if let Some(tbl) = providers.as_table_mut() {
        // `[model_providers.asale]` renders as a dotted sub-table.
        tbl.set_implicit(true);
        let mut entry = toml_edit::Table::new();
        entry["name"] = toml_edit::value("asale");
        entry["base_url"] = toml_edit::value(format!("{}/v1", base_url.trim_end_matches('/')));
        // The proxy serves the Responses API, the only dialect this Codex
        // generation still speaks.
        entry["wire_api"] = toml_edit::value(CODEX_WIRE_API);
        // Codex >= 0.153 picks credentials by auth.json's `auth_mode`: signed in
        // to ChatGPT, it sends the ChatGPT token (or nothing) to a custom
        // provider and ignores OPENAI_API_KEY, so the proxy answers 401. A
        // provider-level bearer wins over both.
        entry[CODEX_BEARER] = toml_edit::value(token);
        if codex_signed_in() {
            entry[CODEX_LOGIN] = toml_edit::value(true);
        }
        tbl.insert(CODEX_PROVIDER_ID, toml_edit::Item::Table(entry));
    }

    // The buy selection: start on the first model, and offer the whole
    // selection in the picker. With no selection ("any model"), Codex keeps its
    // own model and native catalog, topped up with the market's newest releases
    // that this Codex does not know yet (see `codex_catalog::write_unrestricted`).
    match models.first() {
        Some(model) => match crate::codex_catalog::write(models)? {
            // Our catalog publishes market models under native slugs, so what
            // goes here is the carrier — the id Codex will actually send, which
            // the proxy translates back (see `codex_catalog`).
            Some(catalog) => {
                doc[CODEX_MODEL] = toml_edit::value(catalog.start_slug.as_str());
                doc[CODEX_CATALOG] = toml_edit::value(catalog.path.to_string_lossy().as_ref());
            }
            // No catalog could be generated: the picker keeps Codex's own
            // list, but `model` still points at what the user bought — with no
            // alias table to go through, the market id has to travel as itself.
            None => {
                drop_our_catalog(&mut doc, true);
                doc[CODEX_MODEL] = toml_edit::value(model.as_str());
            }
        },
        None => {
            let theirs = doc
                .get(CODEX_CATALOG)
                .and_then(|v| v.as_str())
                .is_some_and(|p| !crate::codex_catalog::is_ours(p));
            // A catalog of the user's own is theirs to keep up to date.
            if !theirs {
                // `model` is only ours when a selection put a carrier there; in
                // "any model" mode it is whatever the user picked in Codex.
                let was_selection = !crate::codex_catalog::unrestricted_applied();
                drop_our_catalog(&mut doc, was_selection);
                if let Some(path) = crate::codex_catalog::write_unrestricted()? {
                    doc[CODEX_CATALOG] = toml_edit::value(path.to_string_lossy().as_ref());
                }
            }
        }
    }
    write_atomic(config_path, &doc.to_string())
}

/// Remove the catalog we generated, and with `also_model` the `model` key that
/// went with it.
///
/// `model_catalog_json` is only ever removed when it points at *our* file, so a
/// user who set up their own catalog keeps it. `model` carries no such marker,
/// which is why it is only dropped alongside a catalog we recognize as ours —
/// otherwise it is indistinguishable from a model the user chose themselves.
fn drop_our_catalog(doc: &mut toml_edit::DocumentMut, also_model: bool) {
    let ours = doc
        .get(CODEX_CATALOG)
        .and_then(|v| v.as_str())
        .is_some_and(crate::codex_catalog::is_ours);
    if ours {
        doc.remove(CODEX_CATALOG);
        if also_model {
            doc.remove(CODEX_MODEL);
        }
    }
    crate::codex_catalog::remove();
}

// ── OpenClaw ───────────────────────────────────────────────────────────────

/// Point OpenClaw at the proxy by adding a provider block it can select.
///
/// Unlike Codex, OpenClaw takes the model list from the config, so the bought
/// models travel under their own market ids — no carrier slugs, no alias table.
/// That is why there is no `codex_catalog` equivalent here.
///
/// `base_url` is not a parameter: OpenClaw is addressed under its own `/{tool}`
/// prefix, which [`proxy_base_for`] owns.
fn apply_openclaw(token: &str, models: &[String]) -> Result<()> {
    let path = primary_config_path("openclaw");
    let mut root = read_json(&path).as_object().cloned().unwrap_or_default();

    let mut provider = Map::new();
    provider.insert("baseUrl".into(), Value::String(proxy_base_for("openclaw")));
    provider.insert("apiKey".into(), Value::String(token.to_string()));
    provider.insert("api".into(), Value::String(OPENCLAW_API.to_string()));
    provider.insert(
        "models".into(),
        Value::Array(models.iter().map(|id| openclaw_model_entry(id)).collect()),
    );

    let models_obj = obj_entry(&mut root, "models");
    models_obj.insert("mode".into(), Value::String(OPENCLAW_MODELS_MODE.to_string()));
    let providers = obj_entry(models_obj, "providers");
    providers.insert(OPENCLAW_PROVIDER_ID.into(), Value::Object(provider));

    // Start on the first bought model. With no selection ("any model") there is
    // nothing specific to point at, so OpenClaw keeps whatever it was on — the
    // provider is still there to be picked from its own model list.
    if let Some(first) = models.first() {
        let defaults = obj_entry(obj_entry(&mut root, "agents"), "defaults");
        obj_entry(defaults, "model")
            .insert("primary".into(), Value::String(format!("{OPENCLAW_PROVIDER_ID}/{first}")));
    }
    write_atomic(&path, &serde_json::to_string_pretty(&Value::Object(root))?)
}

/// One `models[]` entry, in the shape OpenClaw's own provider blocks use.
///
/// The costs are zeroes because the market, not OpenClaw, does the billing —
/// these fields drive its local display only.
fn openclaw_model_entry(id: &str) -> Value {
    serde_json::json!({
        "id": id,
        "name": id,
        "input": ["text"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
    })
}

// ── opencode ───────────────────────────────────────────────────────────────

/// Point opencode at the proxy by adding a provider block it can select.
///
/// Like OpenClaw and unlike Claude Code, opencode takes the model from its own
/// config rather than from the caller's request — so the bought models are
/// written into the provider's `models` map and are the only ones it can offer.
/// A buy switch with an empty selection therefore leaves it with a provider and
/// nothing to pick; the Buy page says so rather than letting that pass as
/// working (the same warning Codex carries, for the same reason).
///
/// `base_url` is not a parameter: opencode is addressed under its own `/{tool}`
/// prefix, which [`proxy_base_for`] owns.
fn apply_opencode(token: &str, models: &[String]) -> Result<()> {
    let path = primary_config_path("opencode");
    // The live file may be a `.jsonc`, and this writer emits plain JSON. A
    // document carrying comments would come back stripped of them, so refuse it
    // instead: a switch that fails loudly is recoverable, one that silently
    // eats the user's annotated config is not. (opencode's own generated stub
    // is comment-free, which is the case that matters in practice.)
    let mut root = match read_raw(&path) {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str::<Value>(&raw)
            .with_context(|| {
                format!(
                    "{} is not plain JSON — asale will not rewrite a config whose comments it would drop",
                    path.display()
                )
            })?
            .as_object()
            .cloned()
            .unwrap_or_default(),
        _ => Map::new(),
    };

    let mut options = Map::new();
    options.insert("baseURL".into(), Value::String(proxy_base_for("opencode")));
    options.insert("apiKey".into(), Value::String(token.to_string()));

    let mut entry = Map::new();
    entry.insert("npm".into(), Value::String(OPENCODE_NPM.to_string()));
    entry.insert("name".into(), Value::String("Asale".into()));
    entry.insert("options".into(), Value::Object(options));
    entry.insert(
        "models".into(),
        Value::Object(models.iter().map(|id| (id.clone(), opencode_model_entry(id))).collect()),
    );

    root.entry("$schema".to_string())
        .or_insert_with(|| Value::String(OPENCODE_SCHEMA.to_string()));
    obj_entry(&mut root, "provider").insert(OPENCODE_PROVIDER_ID.into(), Value::Object(entry));

    // Start on the first bought model. With no selection there is nothing
    // specific to point at, so opencode keeps whatever it was on.
    if let Some(first) = models.first() {
        root.insert("model".into(), Value::String(format!("{OPENCODE_PROVIDER_ID}/{first}")));
    }
    write_atomic(&path, &serde_json::to_string_pretty(&Value::Object(root))?)
}

/// One `models` entry. Only the display name: the limits opencode also accepts
/// there are the vendor's, and asale does not have a per-model answer for them
/// that is better than opencode's own default.
fn opencode_model_entry(id: &str) -> Value {
    serde_json::json!({ "name": id })
}

/// Drop the provider block asale added, and — if it still selects us — the
/// model opencode starts on. Everything else the user configured stays.
fn strip_opencode(raw: &str) -> Option<String> {
    // A document this parser cannot read is one asale never wrote to (`apply`
    // refuses those), so it is the user's — hand it back untouched rather than
    // let `None` be read as "nothing of theirs left, delete it".
    let Some(root) = serde_json::from_str::<Value>(raw).ok().and_then(|v| v.as_object().cloned())
    else {
        return Some(raw.to_string());
    };
    let mut root = root;

    if let Some(Value::Object(providers)) = root.get_mut("provider") {
        providers.remove(OPENCODE_PROVIDER_ID);
        if providers.is_empty() {
            root.remove("provider");
        }
    }
    // Only when it still names our provider — a model the user picked
    // themselves since is theirs to keep.
    let ours = root
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(|m| m.split_once('/').map(|(p, _)| p) == Some(OPENCODE_PROVIDER_ID));
    if ours {
        root.remove("model");
    }

    // A document that is only the `$schema` we wrote is a husk, not a config —
    // leaving it would make a file asale created itself survive the restore
    // that is supposed to remove it.
    //
    // The one case this gets slightly wrong is `strip_all` (restore with no
    // backup recorded) on a machine where opencode had written its own
    // `$schema`-only stub: that stub is deleted too. Chosen deliberately — the
    // stub is the exact file opencode writes for itself on its next start, so
    // the cost is that it regenerates it, whereas the alternative leaves asale's
    // own leftovers on every machine that never had opencode running.
    if root.is_empty() || (root.len() == 1 && root.contains_key("$schema")) {
        return None;
    }
    serde_json::to_string_pretty(&Value::Object(root)).ok()
}

// ── DeepSeek Harness ───────────────────────────────────────────────────────

/// Point DeepSeek Harness at the proxy by owning one `llm-pi-ai` route.
///
/// Two files, because the harness separates them on purpose: `settings.yaml`
/// describes the route and names a credential, and `.credentials.yaml` holds
/// the secret that name resolves to. Writing the token into settings instead
/// would be rejected — there is no field for a literal key on a route — so
/// both files are ours to write and both are in [`config_paths`], hence backed
/// up and restored together.
///
/// The credential store resolves layers in a fixed order, and the one above
/// ours is the *inherited process environment*: an `ASALE_API_KEY` exported in
/// the shell that launched `dsh` outranks the file and is documented as
/// deliberately unwritable from inside. Everything below ours (`$DSH_HOME/.env`
/// and the workspace `.env`) loses to it, so the ordinary machine has asale as
/// the effective source the moment this is written.
///
/// ## The two compat switches
///
/// pi-ai infers a request's shape from the endpoint URL, and an address it does
/// not recognise is addressed as OpenAI itself. Two of those inferences the
/// asale proxy does not accept. Both were checked against dsh 0.1.1-rc.2 by
/// recording what it sends, and they are *not* equally load-bearing:
///
///   * `maxTokensField` — **required, and confirmed by the recording**: without
///     it the output cap goes as `max_completion_tokens`, which the server does
///     not read. With it, `max_tokens`.
///   * `supportsDeveloperRole` — **defensive**: pi-ai sends the system prompt as
///     `role: "developer"` only to a model that declares reasoning, and a model
///     entered by hand on a custom route declares none, so the recording showed
///     `system` either way. It is written anyway because the day a model here
///     does declare reasoning, the failure is silent: the server's translators
///     map only `system`, so a developer-role prompt is relayed as an ordinary
///     message — demoted, not refused.
///
/// Both are written on the route rather than left for the user to discover from
/// a gateway that holds a good key at a reachable address and still refuses
/// every request.
///
/// One thing deliberately *not* worked around: pi-ai's "Fetch available models"
/// sends no `Authorization`, and the server answers `/v1/models` without a key
/// with 401. It costs nothing here — the switch writes the model list itself,
/// which is the case the harness' own docs point a user to when an endpoint
/// does not serve discovery.
fn apply_dsh(token: &str, models: &[String]) -> Result<()> {
    let paths = config_paths("dsh");
    let (settings_path, creds_path) = (&paths[0], &paths[1]);

    // settings.yaml — our route, rewritten whole. The route is asale's own
    // (its id is ours, and the harness forbids renaming one), so there is no
    // user edit inside it to merge with; everything *outside* it is untouched.
    let raw = read_raw(settings_path).unwrap_or_default();
    anyhow::ensure!(
        yaml_is_editable(&raw),
        "{} is not valid YAML — DeepSeek Harness fails to boot on a settings file it cannot \
         parse, so writing the buy settings into it would break every provider you have, not \
         just this one. Fix the file and switch buying on again.",
        settings_path.display()
    );
    let updated = yaml_path_set_block(
        &raw,
        &[DSH_SECTION, "providers", DSH_ROUTE],
        &dsh_route_lines(models),
    );
    write_atomic(settings_path, &updated)?;

    // .credentials.yaml — the secret the route's `apiKeyEnv` names.
    let creds = read_raw(creds_path).unwrap_or_default();
    write_atomic(creds_path, &dsh_credentials_set(&creds, token))?;
    dsh_lock_down(creds_path);
    Ok(())
}

/// The body of our route, as YAML lines at zero indent — [`yaml_path_set_block`]
/// applies the nesting.
///
/// `models` omitted rather than written empty when nothing is selected: the
/// field is optional and an omission serves the installed catalog for the route
/// (which, for a route the catalog does not ship, is nothing at all). An empty
/// list would instead be a route that explicitly declares it serves no models,
/// and the harness rejects deviations in this file loudly, at boot — taking
/// every other provider down with it. So an empty selection leaves the harness
/// with a route and nothing to pick, exactly as it does for opencode, and the
/// Buy page says so.
fn dsh_route_lines(models: &[String]) -> Vec<String> {
    let mut out = vec![
        format!("displayName: asale"),
        format!("apiKeyEnv: {DSH_KEY_ENV}"),
        format!("api: {DSH_API}"),
        format!("baseURL: {}", proxy_base_for("dsh")),
        "compat:".to_string(),
        "  supportsDeveloperRole: false".to_string(),
        "  maxTokensField: max_tokens".to_string(),
    ];
    if !models.is_empty() {
        out.push("models:".to_string());
        for m in models {
            out.push(format!("  - id: {}", yaml_scalar(m)));
        }
    }
    out
}

/// Upsert our key in the credentials document's `refs` space, preserving every
/// other line.
///
/// The document is versioned and every deviation from its shape is a rejection
/// rather than a skipped entry, so a file we create is written with its
/// `version: 1` header. A file that is already there keeps whatever header it
/// has: the harness migrates a pre-release flat document in place at boot, and
/// stamping a version onto one mid-flight would hand its migrator a shape it
/// refuses by name.
fn dsh_credentials_set(raw: &str, token: &str) -> String {
    if raw.trim().is_empty() {
        return format!("version: 1\n\nrefs:\n  {DSH_KEY_ENV}: {}\n", yaml_scalar(token));
    }
    yaml_block_set(raw, "refs", &[(DSH_KEY_ENV, token)])
}

/// Hold the credentials document — and the directory it sits in — to what the
/// harness requires of it.
///
/// Not belt-and-braces: on POSIX the store refuses to *read* a document
/// carrying any group or other permission bit, before parsing it, at boot and
/// on every reload. A file left group-readable by a lenient umask would
/// therefore not be a weaker secret, it would be a harness that fails to start.
/// [`write_atomic`] already sets `0600`; the directory is what it cannot know
/// to narrow.
#[cfg(unix)]
fn dsh_lock_down(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(dir) = path.parent() {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
}

#[cfg(not(unix))]
fn dsh_lock_down(_path: &Path) {}

/// Drop our route from the settings document, keeping every other provider.
fn strip_dsh_settings(raw: &str) -> Option<String> {
    let out = yaml_path_remove(raw, &[DSH_SECTION, "providers", DSH_ROUTE]);
    (!out.trim().is_empty()).then_some(out)
}

/// Drop our key from the credentials document.
///
/// `unset` removes an entry rather than blanking it — an empty value in this
/// file is rejected outright by the store — so the line goes entirely.
fn strip_dsh_credentials(raw: &str) -> Option<String> {
    let out = yaml_key_remove(raw, "refs", DSH_KEY_ENV);
    // A document reduced to its own header holds no credentials; leaving it
    // would be asale's file surviving the restore meant to remove it.
    let meaningful = out
        .lines()
        .map(str::trim)
        .any(|l| !l.is_empty() && !l.starts_with('#') && l != "version: 1" && l != "refs:");
    meaningful.then_some(out)
}

/// Locate a nested mapping by its key path: `(header index, body range, indent)`.
///
/// Each step searches only inside the previous one's body and requires a deeper
/// indent, so a `providers:` belonging to a different section cannot be walked
/// into. A block's body ends at the first real content line indented no deeper
/// than its header — blank lines and comments never end it, since either can sit
/// inside a block.
fn yaml_path_span(lines: &[&str], path: &[&str]) -> Option<(usize, usize, usize, String)> {
    let (mut from, mut to) = (0usize, lines.len());
    let mut found = None;
    for key in path {
        let (idx, indent) = (from..to).find_map(|i| {
            let l = lines[i];
            let indent: String = l.chars().take_while(|c| c.is_whitespace()).collect();
            if let Some((_, _, _, parent)) = &found {
                if indent.len() <= String::len(parent) {
                    return None;
                }
            }
            l[indent.len()..].strip_prefix(*key).filter(|r| r.starts_with(':')).map(|_| (i, indent))
        })?;
        let body_start = idx + 1;
        let body_end = (body_start..to)
            .find(|&i| {
                let t = lines[i].trim();
                !t.is_empty() && !t.starts_with('#') && lines[i].len() - t.len() <= indent.len()
            })
            .unwrap_or(to);
        found = Some((idx, body_start, body_end, indent));
        from = body_start;
        to = body_end;
    }
    found
}

/// One scalar key inside a nested mapping.
fn yaml_path_get(raw: &str, path: &[&str], key: &str) -> Option<String> {
    let lines: Vec<&str> = raw.lines().collect();
    let (_, body_start, body_end, _) = yaml_path_span(&lines, path)?;
    let (idx, indent) = yaml_key_line(&lines, body_start..body_end, key)?;
    let value = lines[idx][indent.len() + key.len() + 1..].trim();
    let value = match value.strip_prefix('"').and_then(|v| v.rfind('"').map(|e| v[..e].to_string())) {
        Some(quoted) => yaml_unescape(&quoted),
        None => value.split('#').next().unwrap_or("").trim().to_string(),
    };
    (!value.is_empty()).then_some(value)
}

/// Replace the mapping at `path` with `body`, creating any missing ancestor.
///
/// Whole-block replacement rather than a key-by-key merge, because the block
/// this writes is asale's alone: a leftover key from an older build (a `compat`
/// switch we have since stopped setting, a model no longer selected) would
/// otherwise accumulate inside it forever. Lines outside the block keep their
/// bytes, comments and ordering.
fn yaml_path_set_block(raw: &str, path: &[&str], body: &[String]) -> String {
    let mut lines: Vec<String> = raw.lines().map(String::from).collect();

    // Deepest existing ancestor, so only what is missing gets created.
    let existing = {
        let view: Vec<&str> = lines.iter().map(String::as_str).collect();
        (0..path.len())
            .rev()
            .find_map(|n| yaml_path_span(&view, &path[..=n]).map(|s| (n, s)))
    };

    let (mut depth, insert_at, indent) = match existing {
        // The block itself is there: cut it out, and put the replacement back
        // where it stood.
        Some((n, (header, _, body_end, indent))) if n + 1 == path.len() => {
            lines.drain(header..body_end);
            (n, header, indent)
        }
        // An ancestor is there: append the rest inside it, after its last real
        // content line so a new key lands in the block rather than after its
        // trailing comments.
        Some((n, (_, body_start, body_end, indent))) => {
            let last = (body_start..body_end)
                .rev()
                .find(|&i| !lines[i].trim().is_empty() && !lines[i].trim().starts_with('#'));
            let at = last.map_or(body_end, |i| i + 1);
            (n + 1, at, format!("{indent}  "))
        }
        // Nothing at all: a new top-level section at the end of the file.
        None => {
            if !lines.is_empty() && !lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.push(String::new());
            }
            (0, lines.len(), String::new())
        }
    };

    let mut out: Vec<String> = Vec::new();
    let mut indent = indent;
    while depth < path.len() {
        out.push(format!("{indent}{}:", path[depth]));
        indent.push_str("  ");
        depth += 1;
    }
    out.extend(body.iter().map(|l| format!("{indent}{l}")));
    lines.splice(insert_at..insert_at, out);
    join_lines(&lines, raw)
}

/// Remove the mapping at `path`, and any ancestor it leaves empty.
fn yaml_path_remove(raw: &str, path: &[&str]) -> String {
    let mut lines: Vec<String> = raw.lines().map(String::from).collect();
    for n in (0..path.len()).rev() {
        let view: Vec<&str> = lines.iter().map(String::as_str).collect();
        let Some((header, body_start, body_end, _)) = yaml_path_span(&view, &path[..=n]) else {
            break;
        };
        // Below the target itself, only prune what our removal emptied — an
        // ancestor still holding another provider is not ours to delete.
        let empty = (body_start..body_end)
            .all(|i| lines[i].trim().is_empty() || lines[i].trim().starts_with('#'));
        if n + 1 < path.len() && !empty {
            break;
        }
        lines.drain(header..body_end);
    }
    join_lines(&lines, raw)
}

/// Remove one key from a top-level block, leaving the block itself in place.
fn yaml_key_remove(raw: &str, section: &str, key: &str) -> String {
    let mut lines: Vec<String> = raw.lines().map(String::from).collect();
    let view: Vec<&str> = lines.iter().map(String::as_str).collect();
    let Some((_, body_start, body_end)) = yaml_block(raw, section) else {
        return raw.to_string();
    };
    let Some((idx, _)) = yaml_key_line(&view, body_start..body_end, key) else {
        return raw.to_string();
    };
    // A comment directly above an entry is that entry's annotation and goes
    // with it — the harness' own writer treats it the same way.
    let mut from = idx;
    while from > body_start && lines[from - 1].trim().starts_with('#') {
        from -= 1;
    }
    lines.drain(from..=idx);
    join_lines(&lines, raw)
}

/// Rejoin edited lines, keeping the original's trailing-newline habit.
fn join_lines(lines: &[String], original: &str) -> String {
    let mut out = lines.join("\n");
    if original.is_empty() || original.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// The object at `parent[key]`, created (or replaced, if it is not an object)
/// so a config with a surprising value there cannot fail the whole switch.
fn obj_entry<'a>(parent: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let slot = parent.entry(key.to_string()).or_insert_with(|| Value::Object(Map::new()));
    if !slot.is_object() {
        *slot = Value::Object(Map::new());
    }
    slot.as_object_mut().expect("just ensured object")
}

/// Drop the provider block asale added, and — if it still selects us — the
/// model the agent starts on. Everything else the user configured stays.
fn strip_openclaw(raw: &str) -> Option<String> {
    let mut root = serde_json::from_str::<Value>(raw).ok()?.as_object()?.clone();

    if let Some(Value::Object(models)) = root.get_mut("models") {
        if let Some(Value::Object(providers)) = models.get_mut("providers") {
            providers.remove(OPENCLAW_PROVIDER_ID);
            if providers.is_empty() {
                models.remove("providers");
            }
        }
        // `mode` is ours to remove only when nothing of ours is left to merge.
        if !models.contains_key("providers") {
            models.remove("mode");
        }
        if models.is_empty() {
            root.remove("models");
        }
    }

    // Only when it still names our provider — a model the user picked
    // themselves since is theirs to keep.
    let ours = root
        .get("agents")
        .and_then(|a| a.get("defaults"))
        .and_then(|d| d.get("model"))
        .and_then(|m| m.get("primary"))
        .and_then(Value::as_str)
        .is_some_and(|p| p.split_once('/').map(|(prov, _)| prov) == Some(OPENCLAW_PROVIDER_ID));
    if ours {
        // Prune the husk the removal leaves behind. `agents.defaults.model: {}`
        // is not something the user configured, and leaving it keeps the
        // document non-empty — which would make a file asale created itself
        // survive the restore that is supposed to remove it.
        if let Some(Value::Object(agents)) = root.get_mut("agents") {
            if let Some(Value::Object(defaults)) = agents.get_mut("defaults") {
                if let Some(Value::Object(model)) = defaults.get_mut("model") {
                    model.remove("primary");
                    if model.is_empty() {
                        defaults.remove("model");
                    }
                }
                if defaults.is_empty() {
                    agents.remove("defaults");
                }
            }
            if agents.is_empty() {
                root.remove("agents");
            }
        }
    }

    if root.is_empty() {
        return None;
    }
    serde_json::to_string_pretty(&Value::Object(root)).ok()
}

// ── Hermes ─────────────────────────────────────────────────────────────────

/// Point Hermes at the proxy: four scalar keys inside its `model:` block.
///
/// `base_url` is not a parameter — Hermes is addressed under its own `/{tool}`
/// prefix, which [`proxy_base_for`] owns.
/// Whether a document is structurally a YAML mapping we can safely edit.
///
/// Not a parser — the daemon carries no YAML crate, and does not need one to
/// answer the question that matters. Every line of a config we may edit is
/// blank, a comment, a document marker, a list item, `key:`, or `key: value`.
/// A line like `MY_FLAG=1` is none of those, and Hermes rejects the **whole
/// file** over it: it falls back to its built-in defaults and drops every user
/// override, the buy switch's included. Editing such a file writes settings
/// that read as applied on this side and are ignored on the other — the switch
/// says "in effect" and nothing about the tool's behaviour has changed.
///
/// So a document that fails this is left alone and reported, rather than
/// written into. The body of a block scalar (`key: |`) is free text and is
/// skipped, since none of its lines are mappings.
fn yaml_is_editable(raw: &str) -> bool {
    let mut block_indent: Option<usize> = None;
    for line in raw.lines() {
        let indent = line.len() - line.trim_start().len();
        let t = line.trim();
        if let Some(open_at) = block_indent {
            if t.is_empty() || indent > open_at {
                continue;
            }
            block_indent = None;
        }
        if t.is_empty() || t.starts_with('#') || t == "---" || t == "..." || t == "-" || t.starts_with("- ") {
            continue;
        }
        let Some((key, value)) = t.split_once(':') else {
            return false;
        };
        // `=` in a key is the shape of an env-file line that wandered into a
        // YAML document — the exact case that started this.
        if key.trim().is_empty() || key.contains('=') {
            return false;
        }
        if matches!(value.trim(), "|" | ">" | "|-" | ">-" | "|+" | ">+") {
            block_indent = Some(indent);
        }
    }
    true
}

fn apply_hermes(token: &str, models: &[String]) -> Result<()> {
    let path = primary_config_path("hermes");
    let raw = read_raw(&path).unwrap_or_default();
    anyhow::ensure!(
        yaml_is_editable(&raw),
        "{} is not valid YAML — Hermes ignores the whole file when it cannot parse it, \
         so writing the buy settings into it would report success and change nothing. \
         Fix the file (Hermes names the offending line on startup) and switch buying on again.",
        path.display()
    );
    let mut pairs = vec![
        (HERMES_PROVIDER, HERMES_PROVIDER_CUSTOM.to_string()),
        (HERMES_BASE_URL, proxy_base_for("hermes")),
        (HERMES_API_KEY, token.to_string()),
    ];
    // With no selection ("any model") Hermes keeps whatever it was on — there
    // is nothing specific to point it at.
    if let Some(first) = models.first() {
        pairs.push((HERMES_MODEL, first.clone()));
    }
    let refs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    write_atomic(&path, &yaml_block_set(&raw, HERMES_SECTION, &refs))
}

/// Remove the keys asale wrote — but only while `base_url` still names our
/// proxy. Past that the user has repointed Hermes themselves, and the values
/// are theirs rather than ours to delete.
fn strip_hermes(raw: &str) -> Option<String> {
    let ours =
        yaml_block_get(raw, HERMES_SECTION, HERMES_BASE_URL).is_some_and(|b| b == proxy_base_for("hermes"));
    if !ours {
        return Some(raw.to_string());
    }
    let out = yaml_block_remove(
        raw,
        HERMES_SECTION,
        &[HERMES_PROVIDER, HERMES_BASE_URL, HERMES_API_KEY, HERMES_MODEL],
    );
    // A bare `model:` with nothing under it is the husk our own keys left
    // behind, and it keeps the document non-empty — which would leave a file
    // asale created itself sitting on disk after the switch is turned off.
    let out = yaml_drop_empty_block(&out, HERMES_SECTION);
    if out.trim().is_empty() {
        return None;
    }
    Some(out)
}

// ── Minimal YAML block editing (comment- and order-preserving) ─────────────
//
// Hermes' config is a 1600-line commented template, and Rust has no
// format-preserving YAML editor the way `toml_edit` is for TOML — a serde
// round-trip would hand the file back stripped of every comment the user
// configures by. So the four keys asale owns are edited in place, line by
// line, exactly as the Gemini dotenv helpers below do for their format.
//
// Scope matters: `base_url` also appears under `auxiliary.compression`, so an
// edit not confined to one top-level block would repoint a section nobody
// asked about. Everything here works on one named block only.

const HERMES_MCP: &[&str] = &["mcp_servers", "asale"];

pub(crate) fn hermes_mcp_url(raw: &str) -> Option<String> {
    yaml_block(raw, "mcp_servers")?;
    yaml_path_get(raw, HERMES_MCP, "url")
}

pub(crate) fn hermes_mcp_put(raw: &str, url: &str, key: &str) -> Result<String> {
    let lines: Vec<_> = raw.lines().collect();
    let mut source = raw.to_owned();
    if let Some((i, start, end, indent)) = yaml_path_span(&lines, &HERMES_MCP[..1]) {
        let header = lines[i].split('#').next().unwrap().trim_end();
        anyhow::ensure!(indent.is_empty() && matches!(header, "mcp_servers:" | "mcp_servers: {}"), "unsupported mcp_servers mapping");
        if header.ends_with("{}") {
            let mut normalized: Vec<_> = lines.iter().map(|line| line.to_string()).collect();
            normalized[i] = lines[i].replacen(" {}", "", 1);
            source = join_lines(&normalized, raw);
        }
        if let Some(first) = lines[start..end].iter().find(|l| !l.trim().is_empty() && !l.trim().starts_with('#')) {
            anyhow::ensure!(first.len() - first.trim_start().len() == 2, "unsupported mcp_servers indentation");
        }
    }
    anyhow::ensure!(yaml_path_span(&lines, HERMES_MCP).is_none() || hermes_mcp_url(raw).as_deref() == Some(url), "another MCP server is named asale");
    Ok(yaml_path_set_block(&source, HERMES_MCP, &[
        format!("url: {}", serde_json::to_string(url)?),
        "headers:".into(),
        format!("  Authorization: {}", serde_json::to_string(&format!("Bearer {key}"))?),
    ]))
}

pub(crate) fn hermes_mcp_drop(raw: &str, url: &str) -> Option<String> {
    (hermes_mcp_url(raw)? == url).then(|| yaml_path_remove(raw, HERMES_MCP))
}

/// A top-level `section:` block: its header line index, and the `[start, end)`
/// range of its body. `None` when the section is not there.
fn yaml_block(raw: &str, section: &str) -> Option<(usize, usize, usize)> {
    let lines: Vec<&str> = raw.lines().collect();
    let header = lines
        .iter()
        .position(|l| l.strip_prefix(section).is_some_and(|r| r.starts_with(':')))?;
    // The body ends at the next line starting a new top-level key: column 0,
    // not a comment, not blank.
    let end = lines[header + 1..]
        .iter()
        .position(|l| matches!(l.chars().next(), Some(c) if !c.is_whitespace() && c != '#'))
        .map(|i| header + 1 + i)
        .unwrap_or(lines.len());
    Some((header, header + 1, end))
}

/// A key's line index and indent inside a block body.
fn yaml_key_line(lines: &[&str], body: std::ops::Range<usize>, key: &str) -> Option<(usize, String)> {
    lines[body.clone()].iter().enumerate().find_map(|(i, l)| {
        let indent: String = l.chars().take_while(|c| c.is_whitespace()).collect();
        if indent.is_empty() {
            return None; // column 0 is not inside the block
        }
        // `key:` exactly — never a comment, and never a longer name that merely
        // starts with these characters.
        l[indent.len()..]
            .strip_prefix(key)
            .filter(|r| r.starts_with(':'))
            .map(|_| (body.start + i, indent))
    })
}

/// Read one scalar key out of a block.
fn yaml_block_get(raw: &str, section: &str, key: &str) -> Option<String> {
    let (_, body_start, body_end) = yaml_block(raw, section)?;
    let lines: Vec<&str> = raw.lines().collect();
    let (idx, indent) = yaml_key_line(&lines, body_start..body_end, key)?;
    let value = lines[idx][indent.len() + key.len() + 1..].trim();
    // An inline `#` ends the value only when it is not inside quotes.
    let value = match value.strip_prefix('"').and_then(|v| v.rfind('"').map(|e| v[..e].to_string())) {
        Some(quoted) => yaml_unescape(&quoted),
        None => value.split('#').next().unwrap_or("").trim().to_string(),
    };
    (!value.is_empty()).then_some(value)
}

/// Upsert scalar keys inside `section`, leaving every other line untouched.
/// The section (and the file) is created when missing.
fn yaml_block_set(raw: &str, section: &str, pairs: &[(&str, &str)]) -> String {
    let mut lines: Vec<String> = raw.lines().map(String::from).collect();
    if yaml_block(raw, section).is_none() {
        if !lines.is_empty() && !lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push(format!("{section}:"));
    }
    for (key, value) in pairs {
        let joined = lines.join("\n");
        let (_, body_start, body_end) = yaml_block(&joined, section).expect("just ensured above");
        let view: Vec<&str> = lines.iter().map(String::as_str).collect();
        match yaml_key_line(&view, body_start..body_end, key) {
            Some((idx, indent)) => lines[idx] = format!("{indent}{key}: {}", yaml_scalar(value)),
            None => {
                // Insert after the block's last real content line, so the key
                // lands inside the block rather than after its trailing
                // comments — and inherits that line's indent.
                let last = (body_start..body_end).rev().find(|i| {
                    let l = &lines[*i];
                    !l.trim().is_empty() && !l.trim_start().starts_with('#') && l.starts_with(char::is_whitespace)
                });
                let (at, indent) = match last {
                    Some(i) => (i + 1, lines[i].chars().take_while(|c| c.is_whitespace()).collect::<String>()),
                    None => (body_start, "  ".to_string()),
                };
                lines.insert(at, format!("{indent}{key}: {}", yaml_scalar(value)));
            }
        }
    }
    let mut body = lines.join("\n");
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body
}

/// Delete keys from a block, leaving everything else — comments included — as
/// it was.
fn yaml_block_remove(raw: &str, section: &str, keys: &[&str]) -> String {
    let mut lines: Vec<String> = raw.lines().map(String::from).collect();
    for key in keys {
        let joined = lines.join("\n");
        let Some((_, body_start, body_end)) = yaml_block(&joined, section) else { break };
        let view: Vec<&str> = lines.iter().map(String::as_str).collect();
        if let Some((idx, _)) = yaml_key_line(&view, body_start..body_end, key) {
            lines.remove(idx);
        }
    }
    let mut body = lines.join("\n");
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body
}

/// Remove a `section:` header whose body has nothing left in it.
///
/// Only when the body is *entirely* blank: a comment under the header is
/// something the user wrote, and a block that still documents itself is not an
/// empty one, however few settings it currently holds.
fn yaml_drop_empty_block(raw: &str, section: &str) -> String {
    let Some((header, body_start, body_end)) = yaml_block(raw, section) else {
        return raw.to_string();
    };
    let lines: Vec<&str> = raw.lines().collect();
    if lines[body_start..body_end].iter().any(|l| !l.trim().is_empty()) {
        return raw.to_string();
    }
    let kept: Vec<&str> =
        lines.iter().enumerate().filter(|(i, _)| *i < header || *i >= body_end).map(|(_, l)| *l).collect();
    let mut body = kept.join("\n");
    if !body.trim().is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body
}

/// A double-quoted YAML scalar. Quoted unconditionally so a value that would
/// otherwise read as another type (a bare `1.0`, `yes`, `null`) stays the
/// string it is.
fn yaml_scalar(v: &str) -> String {
    let escaped = v.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Inverse of [`yaml_scalar`] for the two escapes it produces.
///
/// A reader that cannot undo its own writer is a trap waiting for the first
/// value with a quote in it. Other escapes YAML defines (`\n`, `\t`, …) are
/// passed through as written rather than decoded: nothing here emits them, and
/// guessing at a sequence we did not write would corrupt a value the user set.
fn yaml_unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        match (c, chars.clone().next()) {
            ('\\', Some(next @ ('"' | '\\'))) => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

// ── Gemini CLI ─────────────────────────────────────────────────────────────

/// The auth mode Gemini CLI must be told to use.
///
/// Setting `GEMINI_API_KEY` is not enough on its own: the CLI refuses to start
/// with "Please set an Auth method in settings.json" and, once the variable is
/// exported, with "Invalid auth method selected". It wants the choice recorded,
/// not inferred. Writing the key without this produced a switch that reported
/// "in effect" against a CLI that could not make a single call.
const GEMINI_AUTH_TYPE: &str = "gemini-api-key";

// Antigravity CLI reads only exported environment variables, never .env files.
// https://antigravity.google/docs/cli/install/
const AGY_BLOCK_START: &str = "# >>> asale Antigravity >>>";
const AGY_BLOCK_END: &str = "# <<< asale Antigravity <<<";

fn antigravity_config_paths() -> Vec<PathBuf> {
    let d = tool_dir("antigravity");
    let mut paths = vec![d.join("asale-buy.json"), d.join("settings.json")];
    if cfg!(windows) {
        paths.extend([
            home().join("Documents/PowerShell/Microsoft.PowerShell_profile.ps1"),
            home().join("Documents/WindowsPowerShell/Microsoft.PowerShell_profile.ps1"),
        ]);
    } else {
        paths.push(d.join("asale-env.sh"));
        // Creating .bash_profile would suppress an existing .profile at login.
        let login = [".bash_profile", ".bash_login", ".profile"].into_iter()
            .map(|f| home().join(f)).find(|p| p.exists()).unwrap_or_else(|| home().join(".profile"));
        paths.extend([home().join(".zshrc"), home().join(".bashrc"), login, home().join(".config/fish/config.fish")]);
    }
    paths
}

fn strip_agy_block(raw: &str) -> String {
    let mut out = raw.to_owned();
    while let Some(start) = out.find(AGY_BLOCK_START) {
        let Some(end) = out[start..].find(AGY_BLOCK_END) else { break };
        let mut end = start + end + AGY_BLOCK_END.len();
        if out.as_bytes().get(end) == Some(&b'\n') { end += 1; }
        out.replace_range(start..end, "");
    }
    out
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

// Restore only owned settings so terminal changes made while buying survive.
fn restore_antigravity_user_file(path: &Path, original: Option<&str>) -> Result<()> {
    let Some(raw) = read_raw(path) else { return Ok(()) };
    let restored = if path == tool_dir("antigravity").join("settings.json") {
        let Ok(mut current) = serde_json::from_str::<Value>(&raw) else { return Ok(()) };
        if current["modelProvider"] != "gemini" { return Ok(()) }
        let before = original.and_then(|s| serde_json::from_str::<Value>(s).ok());
        if let Some(obj) = current.as_object_mut() {
            match before.as_ref().and_then(|v| v.get("modelProvider")) {
                Some(value) => { obj.insert("modelProvider".into(), value.clone()); }
                None => { obj.remove("modelProvider"); }
            }
        }
        if current.as_object().is_some_and(|o| o.is_empty()) && original.is_none() { None }
        else { Some(serde_json::to_string_pretty(&current)?) }
    } else {
        let stripped = strip_agy_block(&raw);
        // Preserve an originally empty file, but remove one we created.
        if stripped.is_empty() && original.is_none() { None } else { Some(stripped) }
    };
    match restored {
        Some(value) => write_atomic(path, &value),
        None => { std::fs::remove_file(path)?; Ok(()) }
    }
}

fn apply_antigravity(token: &str, models: &[String]) -> Result<()> {
    let paths = antigravity_config_paths();
    let config = json!({"base_url":proxy_base_for("antigravity"), "api_key":token, "model":models.first()});
    write_atomic(&paths[0], &serde_json::to_string_pretty(&config)?)?;
    anyhow::ensure!(json_is_editable(&paths[1]), "Antigravity settings.json is invalid; repair it before enabling buying");
    let mut settings = read_json(&paths[1]);
    settings["modelProvider"] = json!("gemini");
    write_atomic(&paths[1], &serde_json::to_string_pretty(&settings)?)?;
    let config_path = paths[0].to_string_lossy();
    if !cfg!(windows) {
        let env = format!("export GEMINI_API_KEY={}\nexport GOOGLE_GEMINI_BASE_URL={}\nASALE_AGY_MODEL={}\n",
            shell_quote(token), shell_quote(&proxy_base_for("antigravity")), shell_quote(models.first().map(String::as_str).unwrap_or("")));
        write_atomic(&paths[2], &env)?;
    }
    for path in &paths[if cfg!(windows) { 2 } else { 3 }..] {
        let raw = read_raw(path).unwrap_or_default();
        let original = strip_agy_block(&raw);
        let body = if cfg!(windows) {
            // Read the key at invocation, so rotation does not require another shell restart.
            format!(r#"function global:agy {{
    $asaleConfigPath = '{}'
    if (!(Test-Path -LiteralPath $asaleConfigPath)) {{ & (Get-Command agy -CommandType Application).Source @args; return }}
    $asaleConfig = Get-Content -Raw -LiteralPath $asaleConfigPath | ConvertFrom-Json
    $asaleOldKey = $env:GEMINI_API_KEY
    $asaleOldBase = $env:GOOGLE_GEMINI_BASE_URL
    try {{
        $env:GEMINI_API_KEY = $asaleConfig.api_key
        $env:GOOGLE_GEMINI_BASE_URL = $asaleConfig.base_url
        $asaleModelArgs = @()
        if ($asaleConfig.model) {{ $asaleModelArgs = @('--model', $asaleConfig.model) }}
        & (Get-Command agy -CommandType Application).Source @asaleModelArgs @args
    }} finally {{
        $env:GEMINI_API_KEY = $asaleOldKey
        $env:GOOGLE_GEMINI_BASE_URL = $asaleOldBase
    }}
}}
"#, config_path.replace('\'', "''"))
        } else {
            let env_path = shell_quote(&paths[2].to_string_lossy());
            let invocation = format!("if [ -f {env_path} ]; then . {env_path}; fi; if [ -n \"${{ASALE_AGY_MODEL:-}}\" ]; then exec agy --model \"$ASALE_AGY_MODEL\" \"$@\"; else exec agy \"$@\"; fi");
            if path.extension().is_some_and(|e| e == "fish") {
                format!("function agy\n    sh -c {} sh $argv\nend\n", shell_quote(&invocation))
            } else {
                // A child shell scopes environment changes to this CLI. No key
                // leaks into unrelated Gemini tools in the parent terminal.
                format!("agy() {{ sh -c {} sh \"$@\"; }}\n", shell_quote(&invocation))
            }
        };
        let sep = if original.is_empty() || original.ends_with('\n') { "" } else { "\n" };
        write_atomic(path, &format!("{original}{sep}{AGY_BLOCK_START}\n{body}{AGY_BLOCK_END}\n"))?;
    }
    Ok(())
}

fn gemini_auth_type(settings: &Value) -> Option<&str> {
    settings.get("security")?.get("auth")?.get("selectedType")?.as_str().filter(|s| !s.is_empty())
}

/// Drop the auth mode again, but only while it is still the one we wrote — past
/// that the user has chosen for themselves and the value is theirs.
fn strip_gemini_settings(raw: &str) -> Option<String> {
    let mut v: Value = serde_json::from_str(raw).ok().filter(Value::is_object)?;
    if gemini_auth_type(&v) != Some(GEMINI_AUTH_TYPE) {
        return Some(raw.to_string());
    }
    if let Some(auth) = v.get_mut("security").and_then(|s| s.get_mut("auth")).and_then(Value::as_object_mut) {
        auth.remove("selectedType");
    }
    // Prune the husks our own key left behind, so a settings.json asale created
    // does not survive the switch being turned off as an empty shell.
    for parent in ["security"] {
        let drop_it = v
            .get(parent)
            .and_then(|p| p.get("auth"))
            .and_then(Value::as_object)
            .is_some_and(|a| a.is_empty());
        if drop_it {
            v.get_mut(parent).and_then(Value::as_object_mut).map(|p| p.remove("auth"));
        }
        if v.get(parent).and_then(Value::as_object).is_some_and(|p| p.is_empty()) {
            v.as_object_mut().map(|o| o.remove(parent));
        }
    }
    if v.as_object().is_some_and(Map::is_empty) {
        return None;
    }
    Some(format!("{}\n", serde_json::to_string_pretty(&v).ok()?))
}

const KIMI_BUY_PROVIDER: &str = "asale-buy";

fn apply_kimi(tool: &str, token: &str, models: &[String]) -> Result<()> {
    use toml_edit::{value, DocumentMut, Item, Table};

    let first = models.first().with_context(|| format!("select a model for {}", label(tool)))?;
    let path = primary_config_path(tool);
    let mut doc = match std::fs::read_to_string(&path) {
        Ok(raw) => raw.parse::<DocumentMut>().context("invalid Kimi Code TOML configuration")?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            anyhow::ensure!(tool != "kimi" || !path.with_extension("json").exists(),
                "start Kimi Code CLI once to migrate its legacy JSON configuration");
            DocumentMut::new()
        }
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    let endpoint = proxy_base_for(tool);
    anyhow::ensure!(doc.get("providers").and_then(|p| p.get(KIMI_BUY_PROVIDER)).is_none_or(|p|
        p.get("base_url").and_then(Item::as_str) == Some(endpoint.as_str())),
        "Kimi Code already has a provider named {KIMI_BUY_PROVIDER}");
    remove_kimi_buy_entries(&mut doc)?;
    let mut provider = Table::new();
    provider["type"] = value(if tool == "kimi-desktop" { "openai" } else { "openai_legacy" });
    if tool == "kimi-desktop" {
        provider["display_name"] = value("Asale");
    }
    provider["base_url"] = value(endpoint);
    provider["api_key"] = value(token);
    for key in ["providers", "models"] {
        if doc.get(key).is_none() {
            doc[key] = Item::Table(Table::new());
        }
    }
    doc["providers"].as_table_like_mut().context("invalid Kimi Code providers table")?
        .insert(KIMI_BUY_PROVIDER, Item::Table(provider));

    let entries = doc["models"].as_table_like_mut().context("invalid Kimi Code models table")?;
    let mut seen = std::collections::HashSet::new();
    for model in models.iter().filter(|model| seen.insert(model.as_str())) {
        let id = format!("{KIMI_BUY_PROVIDER}/{model}");
        anyhow::ensure!(entries.get(&id).is_none(),
            "Kimi Code already has a model named {id}");
        let mut entry = Table::new();
        entry["provider"] = value(KIMI_BUY_PROVIDER);
        entry["model"] = value(model.as_str());
        // Leave room for Kimi CLI's default 50,000-token compaction reserve.
        entry["max_context_size"] = value(65_536);
        entries.insert(&id, Item::Table(entry));
    }
    doc["default_model"] = value(format!("{KIMI_BUY_PROVIDER}/{first}"));
    write_atomic(&path, &doc.to_string())
}

fn remove_kimi_buy_entries(doc: &mut toml_edit::DocumentMut) -> Result<()> {
    use toml_edit::Item;

    for key in ["models", "providers"] {
        anyhow::ensure!(doc.get(key).is_none_or(Item::is_table_like), "invalid Kimi Code {key} table");
    }
    let default = doc.get("default_model").and_then(Item::as_str).map(str::to_owned);
    if let Some(models) = doc.get_mut("models").and_then(Item::as_table_like_mut) {
        let ours: Vec<_> = models.iter().filter(|(id, model)| {
            id.starts_with("asale-buy/") && model.get("provider").and_then(Item::as_str) == Some(KIMI_BUY_PROVIDER)
        }).map(|(id, _)| id.to_owned()).collect();
        for id in &ours { models.remove(id); }
        if models.is_empty() { doc.remove("models"); }
        if default.as_ref().is_some_and(|id| ours.contains(id)) { doc.remove("default_model"); }
    }
    if let Some(providers) = doc.get_mut("providers").and_then(Item::as_table_like_mut) {
        providers.remove(KIMI_BUY_PROVIDER);
        if providers.is_empty() { doc.remove("providers"); }
    }
    Ok(())
}

// ── Stripping asale's keys back out ────────────────────────────────────────

fn strip_ours(tool: &str, path: &Path) -> Result<()> {
    let Some(raw) = read_raw(path) else { return Ok(()) };
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let stripped = match (tool, name) {
        ("claude", _) => strip_json_env(&raw, &[
            ANTHROPIC_BASE_URL, ANTHROPIC_AUTH_TOKEN, "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL", "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL", "ANTHROPIC_DEFAULT_FABLE_MODEL",
        ]),
        // Our profile in full — nothing of the user's is in it.
        ("claude-desktop", name) if name == format!("{CD_PROFILE_ID}.json") => None,
        ("claude-desktop", CD_META_FILE) => strip_cd_meta(&raw),
        // Dropping the key, not writing "1p": an absent deployment mode *is*
        // the normal one, and this file only exists at all on a machine the app
        // has run on, where `apply`'s snapshot restores it verbatim anyway.
        ("claude-desktop", _) => strip_json_keys(&raw, &[CD_MODE_KEY]),
        ("codex", "config.toml") => strip_codex_config(&raw),
        ("kimi" | "kimi-desktop", "config.toml") => {
            use toml_edit::{DocumentMut, Item};
            let mut doc = raw.parse::<DocumentMut>().context("invalid Kimi Code TOML configuration")?;
            let endpoint = doc.get("providers").and_then(|p| p.get(KIMI_BUY_PROVIDER))
                .and_then(|p| p.get("base_url")).and_then(Item::as_str);
            if endpoint == Some(proxy_base_for(tool).as_str()) {
                remove_kimi_buy_entries(&mut doc)?;
            }
            let cleaned = doc.to_string();
            (!cleaned.trim().is_empty()).then_some(cleaned)
        }
        ("openclaw", _) => strip_openclaw(&raw),
        ("hermes", _) => strip_hermes(&raw),
        ("opencode", _) => strip_opencode(&raw),
        ("dsh", ".credentials.yaml") => strip_dsh_credentials(&raw),
        ("dsh", _) => strip_dsh_settings(&raw),
        ("antigravity", "settings.json") => strip_json_keys(&raw, &["modelProvider"]),
        ("antigravity", "asale-buy.json" | "asale-env.sh") => None,
        ("antigravity", _) => {
            let stripped = strip_agy_block(&raw);
            (!stripped.trim().is_empty()).then_some(stripped)
        }
        ("gemini", "settings.json") => strip_gemini_settings(&raw),
        ("gemini", _) => strip_dotenv(&raw, &[GEMINI_BASE_URL, GEMINI_API_KEY, GEMINI_MODEL]),
        _ => Some(raw),
    };
    match stripped {
        Some(body) => write_atomic(path, &body),
        // Nothing of the user's left — remove the file we created.
        None => {
            let _ = std::fs::remove_file(path);
            Ok(())
        }
    }
}

/// Remove keys from the top-level `env` object; `None` when the whole document
/// becomes empty.
fn strip_json_env(raw: &str, keys: &[&str]) -> Option<String> {
    let mut obj = serde_json::from_str::<Value>(raw).ok()?.as_object()?.clone();
    if let Some(Value::Object(env)) = obj.get_mut("env") {
        for k in keys {
            env.remove(*k);
        }
        if env.is_empty() {
            obj.remove("env");
        }
    }
    if obj.is_empty() {
        return None;
    }
    serde_json::to_string_pretty(&Value::Object(obj)).ok()
}

/// Remove top-level keys; `None` when the document becomes empty.
fn strip_json_keys(raw: &str, keys: &[&str]) -> Option<String> {
    let mut obj = serde_json::from_str::<Value>(raw).ok()?.as_object()?.clone();
    for k in keys {
        obj.remove(*k);
    }
    if obj.is_empty() {
        return None;
    }
    serde_json::to_string_pretty(&Value::Object(obj)).ok()
}

/// Drop `[model_providers.asale]`, our model selection, and — if it still
/// selects us — `model_provider`.
fn strip_codex_config(raw: &str) -> Option<String> {
    let mut doc = raw.parse::<toml_edit::DocumentMut>().ok()?;
    if doc.get("model_provider").and_then(|v| v.as_str()) == Some(CODEX_PROVIDER_ID) {
        doc.remove("model_provider");
    }
    drop_our_catalog(&mut doc, true);
    let drop_table = match doc.get_mut("model_providers").and_then(|p| p.as_table_mut()) {
        Some(tbl) => {
            tbl.remove(CODEX_PROVIDER_ID);
            tbl.is_empty()
        }
        None => false,
    };
    if drop_table {
        doc.remove("model_providers");
    }
    let out = doc.to_string();
    if out.trim().is_empty() {
        return None;
    }
    Some(out)
}

/// Remove `KEY=` lines; `None` when no non-blank line remains.
fn strip_dotenv(raw: &str, keys: &[&str]) -> Option<String> {
    let kept: Vec<&str> = raw
        .lines()
        .filter(|line| {
            let t = line.trim();
            match t.split_once('=') {
                Some((k, _)) if !t.starts_with('#') => !keys.contains(&k.trim()),
                _ => true,
            }
        })
        .collect();
    if kept.iter().all(|l| l.trim().is_empty()) {
        return None;
    }
    let mut body = kept.join("\n");
    if !body.ends_with('\n') {
        body.push('\n');
    }
    Some(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_catalog::HOME_LOCK;

    #[test]
    fn antigravity_restore_keeps_later_user_edits_and_bash_login_profile() {
        with_temp_home(|| {
            let settings = tool_dir("antigravity").join("settings.json");
            write_atomic(&settings, r#"{"modelProvider":"original","theme":"dark"}"#).unwrap();
            write_atomic(&home().join(".profile"), "export USER_SETTING=original\n").unwrap();
            let backup = apply("antigravity", "unused", "key", &[]).unwrap();
            assert!(!home().join(".bash_profile").exists());
            let profile = home().join(".profile");
            write_atomic(&profile, &format!("{}export LATER_EDIT=kept\n", read_raw(&profile).unwrap())).unwrap();
            let mut current = read_json(&settings);
            current["theme"] = json!("light");
            write_atomic(&settings, &current.to_string()).unwrap();
            restore("antigravity", &backup).unwrap();
            assert_eq!(read_raw(&profile).unwrap(), "export USER_SETTING=original\nexport LATER_EDIT=kept\n");
            assert_eq!(read_json(&settings)["modelProvider"], "original");
            assert_eq!(read_json(&settings)["theme"], "light");
        });
    }

    #[test]
    fn antigravity_bad_settings_roll_back_partial_configuration() {
        with_temp_home(|| {
            let settings = tool_dir("antigravity").join("settings.json");
            write_atomic(&settings, "{invalid").unwrap();
            assert!(apply("antigravity", "unused", "key", &[]).is_err());
            assert_eq!(read_raw(&settings).unwrap(), "{invalid");
            assert!(!tool_dir("antigravity").join("asale-buy.json").exists());
            assert!(!home().join(".zshrc").exists());
        });
    }

    #[test]
    fn antigravity_buy_config_is_scoped_and_restores_the_users_settings() {
        with_temp_home(|| {
            let paths = antigravity_config_paths();
            write_atomic(&paths[1], r#"{"modelProvider":"original","theme":"dark"}"#).unwrap();
            let profile = &paths[if cfg!(windows) { 2 } else { 3 }];
            write_atomic(profile, "# user profile\n").unwrap();
            let backup = apply("antigravity", "unused", "test-key", &["gemini-3.5-flash".into()]).unwrap();
            assert_eq!(read_json(&paths[1])["modelProvider"], "gemini");
            assert_eq!(read_json(&paths[1])["theme"], "dark");
            assert!(points_at_proxy("antigravity"));
            assert_eq!(for_request_path("/antigravity/v1beta/models/m:generateContent"), Some("antigravity"));
            assert_eq!(strip_tool_prefix("/antigravity/v1beta/models/m:generateContent"), "/v1beta/models/m:generateContent");
            apply("antigravity", "unused", "rotated", &[]).unwrap();
            assert_eq!(read_raw(profile).unwrap().matches(AGY_BLOCK_START).count(), 1);
            assert!(read_json(&paths[0])["model"].is_null());
            restore("antigravity", &backup).unwrap();
            assert_eq!(read_raw(profile).unwrap(), "# user profile\n");
            assert_eq!(read_json(&paths[1])["modelProvider"], "original");
            assert!(!paths[0].exists());
            assert!(!points_at_proxy("antigravity"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_shell_wrapper_exports_credentials_only_to_the_cli() {
        with_temp_home(|| {
            use std::os::unix::fs::PermissionsExt;
            let bin_dir = home().join("bin");
            let stub = bin_dir.join("agy");
            write_atomic(&stub, "#!/bin/sh\nprintf '%s\\n' \"$GEMINI_API_KEY\" \"$GOOGLE_GEMINI_BASE_URL\" \"$@\"\n").unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();
            let key = "test'key $(must-not-execute)";
            apply("antigravity", "unused", key, &["gemini-3.5-flash".into()]).unwrap();
            let profile = home().join(".bashrc");
            let output = std::process::Command::new("sh")
                .args(["-c", ". \"$1\"; agy --print \"hello world\"; printf 'parent:%s\\n' \"${GEMINI_API_KEY-unset}\"", "sh"])
                .arg(profile).env_remove("GEMINI_API_KEY")
                .env("PATH", format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default()))
                .output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert_eq!(stdout.lines().collect::<Vec<_>>(), vec![key, &proxy_base_for("antigravity"), "--model", "gemini-3.5-flash", "--print", "hello world", "parent:unset"]);
        });
    }

    fn with_temp_home<T>(f: impl FnOnce() -> T) -> T {
        let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var("HOME").ok();
        let tmp = std::env::temp_dir().join(format!("asale-tool-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        // Never shell out to a real codex during tests: whether one is
        // installed must not change what these assert.
        std::env::set_var("ASALE_CODEX_BIN", tmp.join("codex-stub"));
        // `$HOME` does not contain Hermes: it resolves its own directory from
        // `HERMES_HOME`, which its installer sets to `%LOCALAPPDATA%\hermes` on
        // Windows. Left alone, every test here would read and rewrite the
        // machine's actual Hermes config.
        let prev_hermes = std::env::var("HERMES_HOME").ok();
        std::env::set_var("HERMES_HOME", tmp.join(".hermes"));
        // Same trap on opencode's side: it resolves its config directory from
        // `XDG_CONFIG_HOME` when that is set, so a developer whose shell exports
        // one would have these tests rewriting their real opencode config.
        let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        std::env::set_var("XDG_CONFIG_HOME", tmp.join(".config"));
        // And the third of the same kind: DeepSeek Harness takes its home from
        // `$DSH_HOME` when set, which on a machine that has one would put these
        // tests inside the developer's real harness — credentials file included.
        let prev_dsh = std::env::var("DSH_HOME").ok();
        std::env::set_var("DSH_HOME", tmp.join(".dsh"));
        let out = f();
        match prev_dsh {
            Some(p) => std::env::set_var("DSH_HOME", p),
            None => std::env::remove_var("DSH_HOME"),
        }
        match prev_xdg {
            Some(p) => std::env::set_var("XDG_CONFIG_HOME", p),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev {
            Some(p) => std::env::set_var("HOME", p),
            None => std::env::remove_var("HOME"),
        }
        match prev_hermes {
            Some(p) => std::env::set_var("HERMES_HOME", p),
            None => std::env::remove_var("HERMES_HOME"),
        }
        std::env::remove_var("ASALE_CODEX_BIN");
        let _ = std::fs::remove_dir_all(&tmp);
        out
    }

    /// Install a fake `codex debug models` that prints `slugs` as its catalog,
    /// most-preferred carrier first.
    fn codex_stub(slugs: &[&str]) {
        codex_stub_versioned(slugs, "codex-cli 0.1.0")
    }

    /// The same stub, answering `--version` with `version` — which is what
    /// decides whether the catalog it generated is still current.
    fn codex_stub_versioned(slugs: &[&str], version: &str) {
        let entries: Vec<String> = slugs
            .iter()
            .enumerate()
            .map(|(i, s)| {
                format!(r#"{{"slug":"{s}","visibility":"list","priority":{i},"base_instructions":"native"}}"#)
            })
            .collect();
        let path = home().join("codex-stub");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo '{version}'; exit 0; }}\ncat <<'JSON'\n{{\"models\":[{}]}}\nJSON\n",
                entries.join(",")
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn models(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn claude_apply_preserves_other_keys_and_restore_is_verbatim() {
        with_temp_home(|| {
            let path = primary_config_path("claude");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let original = "{\n  \"env\": { \"FOO\": \"bar\", \"ANTHROPIC_API_KEY\": \"sk-old\" },\n  \"permissions\": { \"allow\": [\"Bash\"] }\n}";
            std::fs::write(&path, original).unwrap();

            let backup = apply("claude", "http://127.0.0.1:9787", "sk-asale-xyz", &[]).unwrap();
            assert!(backup.had_existing());

            let obj = read_json(&path);
            let env = obj.get("env").unwrap();
            assert_eq!(env.get(ANTHROPIC_BASE_URL).unwrap(), "http://127.0.0.1:9787");
            assert_eq!(env.get(ANTHROPIC_AUTH_TOKEN).unwrap(), "sk-asale-xyz");
            assert_eq!(env.get("FOO").unwrap(), "bar", "unrelated env preserved");
            assert!(env.get(ANTHROPIC_API_KEY).is_none(), "stale api key cleared");
            assert!(obj.get("permissions").is_some(), "unrelated keys preserved");
            assert_eq!(current_base_url("claude").as_deref(), Some("http://127.0.0.1:9787"));

            restore("claude", &backup).unwrap();
            assert_eq!(read_raw(&path).unwrap(), original, "restore is byte-exact");
        });
    }

    #[test]
    fn clearing_claude_models_removes_overrides_and_preserves_backup() {
        with_temp_home(|| {
            let path = primary_config_path("claude");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let original = r#"{"env":{"OTHER":"keep","ANTHROPIC_MODEL":"user-model","ANTHROPIC_DEFAULT_OPUS_MODEL":"user-opus"}}"#;
            std::fs::write(&path, original).unwrap();
            let backup = apply("claude", "http://127.0.0.1:9787", "test-key", &models(&["claude-sonnet-6", "claude-opus-6"])).unwrap();
            assert_eq!(read_json(&path)["env"]["ANTHROPIC_MODEL"], "claude-sonnet-6");

            apply("claude", "http://127.0.0.1:9787", "test-key", &[]).unwrap();
            let obj = read_json(&path);
            let env = &obj["env"];
            for key in ["ANTHROPIC_MODEL", "ANTHROPIC_DEFAULT_SONNET_MODEL", "ANTHROPIC_DEFAULT_OPUS_MODEL", "ANTHROPIC_DEFAULT_HAIKU_MODEL", "ANTHROPIC_DEFAULT_FABLE_MODEL"] {
                assert!(env.get(key).is_none(), "stale override: {key}");
            }
            assert_eq!(env["OTHER"], "keep");
            assert_eq!(env[ANTHROPIC_AUTH_TOKEN], "test-key");
            assert_eq!(current_base_url("claude").as_deref(), Some("http://127.0.0.1:9787"));
            restore("claude", &backup).unwrap();
            assert_eq!(read_raw(&path).unwrap(), original);
        });
    }

    #[test]
    fn hermes_mcp_preserves_comments_and_other_servers() {
        let url = "https://gw.example/v1/mcp";
        let empty = "# mcp_servers: {}\nmcp_servers: {}\n";
        let added = hermes_mcp_put(empty, url, "secret").unwrap();
        assert!(added.starts_with("# mcp_servers: {}\nmcp_servers:\n"));
        assert!(added.contains("      Authorization: \"Bearer secret\""));
        let raw = "mcp_servers:\n  docs:\n    url: https://docs.example\n";
        let added = hermes_mcp_put(raw, url, "secret").unwrap();
        assert!(hermes_mcp_put(&added, "https://other", "key").is_err());
        assert_eq!(hermes_mcp_drop(&added, url).unwrap(), raw);
    }

    #[test]
    #[cfg(not(windows))]
    fn mcp_survives_buy_model_changes_and_can_be_removed_independently() {
        with_temp_home(|| {
            use crate::agent_mcp::{add, present, remove, supported};
            let gw = "https://gw.example";
            for tool in ["claude", "claude-desktop", "codex", "opencode", "antigravity", "openclaw", "hermes"] {
                assert!(supported(tool));
                apply(tool, "http://localhost:1234", "token", &[]).unwrap();
                add(tool, gw, "first").unwrap();
                assert!(present(tool, gw), "{tool}");
                apply(tool, "http://localhost:1234", "token", &["model-b".into()]).unwrap();
                assert!(present(tool, gw), "{tool}");
                add(tool, gw, "second").unwrap();
                remove(tool, "https://other.example").unwrap();
                assert!(present(tool, gw), "{tool}");
                remove(tool, gw).unwrap();
                assert!(!present(tool, gw), "{tool}");
            }
        });
    }

    #[test]
    fn claude_desktop_publishes_role_slots_and_leaves_nothing_behind() {
        with_temp_home(|| {
            let paths = config_paths("claude-desktop");
            let (normal, threep, meta, profile) = (&paths[0], &paths[1], &paths[2], &paths[3]);
            // A machine the app has run on: its own settings, and somebody
            // else's profile already applied.
            std::fs::create_dir_all(normal.parent().unwrap()).unwrap();
            std::fs::write(normal, "{\n  \"locale\": \"en-US\"\n}").unwrap();
            std::fs::create_dir_all(meta.parent().unwrap()).unwrap();
            std::fs::write(
                meta,
                "{\"appliedId\":\"11111111-0000-4000-8000-000000000001\",\"entries\":[{\"id\":\"11111111-0000-4000-8000-000000000001\",\"name\":\"theirs\"}]}",
            )
            .unwrap();

            let models = vec!["kimi-k2-thinking".to_string(), "deepseek-v3".to_string()];
            let backup = apply("claude-desktop", "unused", "sk-asale-xyz", &models).unwrap();

            // Third-party mode, in both directories.
            assert_eq!(read_json(normal).get(CD_MODE_KEY).unwrap(), "3p");
            assert_eq!(read_json(threep).get(CD_MODE_KEY).unwrap(), "3p");
            assert_eq!(
                read_json(normal).get("locale").unwrap(),
                "en-US",
                "the app's own settings survive"
            );

            // The profile: our gateway, and the selection under role slots the
            // app will accept — never under the market's own model ids.
            let prof = read_json(profile);
            assert_eq!(prof.get("inferenceProvider").unwrap(), "gateway");
            assert_eq!(prof.get("inferenceGatewayApiKey").unwrap(), "sk-asale-xyz");
            assert_eq!(
                prof.get("inferenceGatewayBaseUrl").unwrap(),
                &Value::String(proxy_base_for("claude-desktop"))
            );
            let published = prof.get("inferenceModels").unwrap().as_array().unwrap();
            assert_eq!(published[0]["name"], "claude-sonnet");
            assert_eq!(published[0]["labelOverride"], "kimi-k2-thinking");
            assert_eq!(published[1]["name"], "claude-opus");
            assert_eq!(published.len(), 2, "one slot per selected model");
            assert!(points_at_proxy("claude-desktop"));

            // The index names ours as applied, and keeps theirs listed.
            let m = read_json(meta);
            assert_eq!(m.get("appliedId").unwrap(), CD_PROFILE_ID);
            assert_eq!(m.get("entries").unwrap().as_array().unwrap().len(), 2);

            restore("claude-desktop", &backup).unwrap();

            // Files that existed come back byte-exact; ours go away entirely,
            // and the profile somebody else had applied is applied again.
            assert_eq!(read_json(normal).get(CD_MODE_KEY), None);
            assert!(read_raw(profile).is_none(), "our profile is gone");
            assert!(read_raw(threep).is_none(), "the file we created is gone");
            let m = read_json(meta);
            assert_eq!(m.get("appliedId").unwrap(), "11111111-0000-4000-8000-000000000001");
            assert_eq!(m.get("entries").unwrap().as_array().unwrap().len(), 1);
            assert!(!points_at_proxy("claude-desktop"));
        });
    }

    #[test]
    fn a_desktop_app_switched_back_to_its_normal_mode_reads_as_drift() {
        with_temp_home(|| {
            let models = vec!["kimi-k2-thinking".to_string()];
            apply("claude-desktop", "unused", "sk-1", &models).unwrap();
            assert!(points_at_proxy("claude-desktop"));

            // What the app itself writes when the user takes its sign-in offer:
            // the profile still names our proxy, but nothing reads it.
            let normal = &config_paths("claude-desktop")[0];
            let mut obj = read_json(normal).as_object().cloned().unwrap();
            obj.insert(CD_MODE_KEY.into(), Value::String("1p".into()));
            write_atomic(normal, &serde_json::to_string_pretty(&Value::Object(obj)).unwrap())
                .unwrap();

            assert!(!points_at_proxy("claude-desktop"), "1p is not in effect");
            assert!(needs_reapply("claude-desktop"), "and the daemon puts it back");
        });
    }

    #[test]
    fn claude_desktop_refuses_to_rewrite_a_config_it_cannot_parse() {
        with_temp_home(|| {
            let path = &config_paths("claude-desktop")[0];
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let original = "{ this is not json";
            std::fs::write(path, original).unwrap();
            assert!(apply("claude-desktop", "unused", "sk-1", &[]).is_err());
            assert_eq!(read_raw(path).unwrap(), original, "left exactly as it was");
        });
    }

    #[test]
    fn a_desktop_role_slot_resolves_to_the_model_it_stands_for() {
        let bought = vec!["gpt-6-sol".into(), "claude-opus-5-5".into(), "gemini-4-pro".into(), "kimi-k3".into()];
        for (idx, (role, legacy)) in CLAUDE_DESKTOP_ROLES.iter().zip(CLAUDE_DESKTOP_LEGACY_ROLES).enumerate() {
            assert_eq!(claude_desktop_alias(role, &bought).as_deref(), Some(bought[idx].as_str()));
            assert_eq!(claude_desktop_alias(legacy, &bought).as_deref(), Some(bought[idx].as_str()));
        }
        let models = vec!["kimi-k2-thinking".to_string(), "deepseek-v3".to_string()];
        assert_eq!(
            claude_desktop_alias("claude-sonnet", &models).as_deref(),
            Some("kimi-k2-thinking")
        );
        assert_eq!(claude_desktop_alias("claude-opus", &models).as_deref(), Some("deepseek-v3"));
        // An unpublished slot — the app asks for these on its own — falls back
        // to the first selected model rather than failing.
        assert_eq!(
            claude_desktop_alias("claude-fable", &models).as_deref(),
            Some("kimi-k2-thinking")
        );
        // Not a slot at all, and nothing selected: nothing to resolve to.
        assert_eq!(claude_desktop_alias("gpt-5", &models), None);
        assert_eq!(claude_desktop_alias("claude-sonnet", &[]), None);
    }

    #[test]
    fn claude_apply_creates_file_and_restore_removes_it() {
        with_temp_home(|| {
            let path = primary_config_path("claude");
            assert!(read_raw(&path).is_none());
            let backup = apply("claude", "http://127.0.0.1:9787", "sk-1", &[]).unwrap();
            assert!(!backup.had_existing());
            restore("claude", &backup).unwrap();
            assert!(read_raw(&path).is_none(), "file removed since it never existed");
        });
    }

    #[test]
    fn missing_or_drifted_codex_catalog_requires_repair() {
        with_temp_home(|| {
            codex_stub(&["gpt-5.5"]);
            let selected = models(&["claude-opus-5"]);
            assert!(!codex_models_match(&selected));
            assert!(codex_models_match(&[]));
            apply("codex", "http://127.0.0.1:9787", "sk-a", &selected).unwrap();
            assert!(codex_models_match(&selected));
            assert!(!codex_models_match(&models(&["gemini-4-argon"])));
            std::fs::remove_file(crate::codex_catalog::aliases_path()).unwrap();
            assert!(!codex_models_match(&selected));
            apply("codex", "http://127.0.0.1:9787", "sk-a", &selected).unwrap();
            std::fs::remove_file(crate::codex_catalog::path()).unwrap();
            assert!(!codex_models_match(&selected));
        });
    }

    #[test]
    fn a_codex_upgrade_makes_the_generated_catalog_need_reapplying() {
        // The catalog entry schema is Codex's, unversioned, and a Codex that
        // cannot deserialize the `model_catalog_json` it is pointed at refuses
        // to run *anything* — so an upgrade that adds a field silently bricks
        // every Codex command until the config is applied again.
        with_temp_home(|| {
            codex_stub_versioned(&["gpt-5.5"], "codex-cli 0.146.0");
            std::fs::create_dir_all(config_paths("codex")[0].parent().unwrap()).unwrap();
            apply("codex", "http://127.0.0.1:9787", "sk-a", &models(&["claude-opus-5"])).unwrap();
            assert!(!needs_reapply("codex"), "freshly generated against this Codex");

            codex_stub_versioned(&["gpt-5.5"], "codex-cli 0.147.0");
            assert!(needs_reapply("codex"), "the catalog was built by a Codex that is no longer installed");

            apply("codex", "http://127.0.0.1:9787", "sk-a", &models(&["claude-opus-5"])).unwrap();
            assert!(!needs_reapply("codex"), "re-applying rebuilds it against the installed Codex");
        });
    }

    #[test]
    fn codex_keeps_login_across_apply_expiry_and_legacy_restore() {
        with_temp_home(|| {
            let auth = tool_dir("codex").join("auth.json");
            let live = r#"{"tokens":{"access_token":"a.eyJleHAiOjQxMDI0NDQ4MDB9.b"},"OPENAI_API_KEY":"personal"}"#;
            write_atomic(&auth, live).unwrap();
            let mut backup = apply("codex", "http://localhost", "buyer", &[]).unwrap();
            assert_eq!(backup.files.len(), 1);
            assert_eq!(read_raw(&auth).unwrap(), live);
            assert!(read_raw(&primary_config_path("codex")).unwrap().contains("requires_openai_auth = true"));
            let expired = r#"{"tokens":{"access_token":"a.eyJleHAiOjF9.b"}}"#;
            write_atomic(&auth, expired).unwrap();
            assert!(!codex_provider_current());
            apply("codex", "http://localhost", "rotated", &[]).unwrap();
            assert!(!read_raw(&primary_config_path("codex")).unwrap().contains(CODEX_LOGIN));
            backup.files.push(FileBackup { path: auth.display().to_string(), raw: Some(live.into()) });
            restore("codex", &backup).unwrap();
            assert_eq!(read_raw(&auth).unwrap(), expired);
        });
    }

    #[test]
    fn codex_switches_active_provider_and_restores() {
        with_temp_home(|| {
            codex_stub(&["gpt-5.5", "gpt-5.2", "gpt-5.4"]);
            let paths = config_paths("codex");
            std::fs::create_dir_all(paths[0].parent().unwrap()).unwrap();
            let original = "model = \"gpt-5-codex\"\nmodel_provider = \"openai\"\n\n[model_providers.openai]\nname = \"OpenAI\"\nbase_url = \"https://api.openai.com/v1\"\n";
            std::fs::write(&paths[0], original).unwrap();

            let backup = apply(
                "codex",
                "http://127.0.0.1:9787",
                "sk-asale-codex",
                &models(&["claude-fable-5", "claude-opus-5"]),
            )
            .unwrap();
            assert_eq!(current_base_url("codex").as_deref(), Some("http://127.0.0.1:9787/v1"));
            let cfg = read_raw(&paths[0]).unwrap();
            assert!(cfg.contains("[model_providers.openai]"), "user's provider preserved");
            assert!(!cfg.contains(CODEX_LOGIN));

            let doc = cfg.parse::<toml_edit::DocumentMut>().unwrap();
            assert_eq!(
                doc["model_providers"][CODEX_PROVIDER_ID]["wire_api"].as_str(),
                Some("responses"),
                "`chat` is rejected outright by Codex >= 0.146"
            );
            assert_eq!(
                doc["model_providers"][CODEX_PROVIDER_ID][CODEX_BEARER].as_str(),
                Some("sk-asale-codex"),
                "a ChatGPT-signed-in Codex ignores OPENAI_API_KEY"
            );
            assert!(codex_provider_current(), "an old config without it gets reapplied");
            assert_eq!(
                doc[CODEX_MODEL].as_str(),
                Some("gpt-5.5"),
                "starts on the slug carrying the first bought model, not the market id"
            );
            let catalog = doc[CODEX_CATALOG].as_str().unwrap();
            assert!(crate::codex_catalog::is_ours(catalog), "points at the catalog we generated");

            // Both bought models are offered, each wearing a native slug so the
            // desktop app's allowlist lets it through; the spare native is kept
            // for the app's internal lookups but taken out of the picker.
            let listed = std::fs::read_to_string(catalog).unwrap();
            let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
            let slugs: Vec<(&str, &str, &str)> = listed["models"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| {
                    (
                        m["slug"].as_str().unwrap(),
                        m["visibility"].as_str().unwrap(),
                        m["display_name"].as_str().unwrap_or_default(),
                    )
                })
                .collect();
            assert_eq!(
                slugs,
                [
                    ("gpt-5.5", "list", "claude-fable-5"),
                    ("gpt-5.2", "list", "claude-opus-5"),
                    ("gpt-5.4", "hide", ""),
                ]
            );
            assert_eq!(crate::codex_catalog::alias_for("gpt-5.5").as_deref(), Some("claude-fable-5"));
            assert_eq!(crate::codex_catalog::alias_for("gpt-5.4"), None, "an unused carrier stands for nothing");

            restore("codex", &backup).unwrap();
            assert_eq!(read_raw(&paths[0]).unwrap(), original, "restore is byte-exact");
            assert!(!tool_dir("codex").join("auth.json").exists());
            assert!(!crate::codex_catalog::path().exists(), "the generated catalog goes with it");
            assert!(!crate::codex_catalog::aliases_path().exists(), "and the alias table");
        });
    }

    #[test]
    fn codex_offers_every_bought_model_even_past_the_native_slugs() {
        with_temp_home(|| {
            codex_stub(&["gpt-5.5", "gpt-5.2"]);
            let paths = config_paths("codex");
            std::fs::create_dir_all(paths[0].parent().unwrap()).unwrap();

            let bought = models(&["claude-fable-5", "claude-opus-5", "claude-haiku-5", "gpt-5.2"]);
            apply("codex", "http://127.0.0.1:9787", "sk-asale-codex", &bought).unwrap();

            let listed: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(crate::codex_catalog::path()).unwrap())
                    .unwrap();
            let offered: Vec<&str> = listed["models"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["visibility"] == "list")
                .map(|m| m["display_name"].as_str().unwrap())
                .collect();
            assert_eq!(
                offered,
                ["claude-fable-5", "gpt-5.2", "claude-opus-5", "claude-haiku-5"],
                "the whole selection is browsable; only two natives were free to carry one"
            );
            // The third one had to be published under a slug of its own, cloned
            // from a native so it inherits the harness prompt.
            let synth = listed["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["slug"] == "claude-haiku-5")
                .expect("published under the market id");
            assert_eq!(synth["base_instructions"], "native", "cloned, not hand-authored");
            assert_eq!(
                crate::codex_catalog::alias_for("claude-haiku-5").as_deref(),
                Some("claude-haiku-5"),
                "a synthesized slug stands for itself"
            );
            assert_eq!(crate::codex_catalog::alias_for("gpt-5.5").as_deref(), Some("claude-fable-5"));
            assert_eq!(
                crate::codex_catalog::alias_for("gpt-5.2").as_deref(),
                Some("gpt-5.2"),
                "a bought model Codex already knows keeps its own slug"
            );
        });
    }

    #[test]
    fn codex_without_a_selection_leaves_the_model_and_catalog_alone() {
        with_temp_home(|| {
            codex_stub(&["gpt-5.2"]);
            let paths = config_paths("codex");
            std::fs::create_dir_all(paths[0].parent().unwrap()).unwrap();
            std::fs::write(&paths[0], "model = \"gpt-5-codex\"\n").unwrap();

            apply("codex", "http://127.0.0.1:9787", "sk-asale-codex", &[]).unwrap();

            let doc = read_raw(&paths[0]).unwrap().parse::<toml_edit::DocumentMut>().unwrap();
            assert_eq!(doc[CODEX_MODEL].as_str(), Some("gpt-5-codex"), "'any model' keeps the user's own");
            assert!(doc.get(CODEX_CATALOG).is_none(), "and its own picker");
            assert!(!crate::codex_catalog::path().exists());
        });
    }

    #[test]
    fn codex_without_a_selection_adds_market_models_this_codex_lacks() {
        with_temp_home(|| {
            codex_stub(&["gpt-5.2", "gpt-6.2-astra"]);
            let paths = config_paths("codex");
            std::fs::create_dir_all(paths[0].parent().unwrap()).unwrap();
            std::fs::write(&paths[0], "model = \"gpt-6.2-astra\"\n").unwrap();
            crate::codex_catalog::set_market_models(&models(&["gpt-6.3-astra", "gpt-6.2-astra"])).unwrap();
            assert!(!codex_models_match(&[]), "a market list not applied yet is drift");

            apply("codex", "http://127.0.0.1:9787", "sk-asale-codex", &[]).unwrap();

            let doc = read_raw(&paths[0]).unwrap().parse::<toml_edit::DocumentMut>().unwrap();
            assert_eq!(doc[CODEX_MODEL].as_str(), Some("gpt-6.2-astra"), "the user's model stays");
            assert!(doc[CODEX_CATALOG].as_str().is_some_and(crate::codex_catalog::is_ours));
            let catalog: Value =
                serde_json::from_str(&std::fs::read_to_string(crate::codex_catalog::path()).unwrap()).unwrap();
            let entries = catalog["models"].as_array().unwrap();
            let slugs: Vec<&str> = entries.iter().map(|e| e["slug"].as_str().unwrap()).collect();
            assert_eq!(slugs, ["gpt-6.3-astra", "gpt-5.2", "gpt-6.2-astra"], "only the unknown one is added, first");
            assert_eq!(entries[0]["visibility"], "list");
            assert!(
                entries.iter().skip(1).all(|e| e["visibility"] != "hide"),
                "natives are left as Codex ships them"
            );
            assert_eq!(crate::codex_catalog::alias_for("gpt-6.3-astra").as_deref(), Some("gpt-6.3-astra"));
            assert!(codex_models_match(&[]));

            // A model the user picked from our catalog survives a market change.
            std::fs::write(&paths[0], read_raw(&paths[0]).unwrap().replace("gpt-6.2-astra", "gpt-6.3-astra")).unwrap();
            crate::codex_catalog::set_market_models(&models(&["gpt-6.4-astra"])).unwrap();
            assert!(!codex_models_match(&[]), "a market change is drift");
            apply("codex", "http://127.0.0.1:9787", "sk-asale-codex", &[]).unwrap();
            let doc = read_raw(&paths[0]).unwrap().parse::<toml_edit::DocumentMut>().unwrap();
            assert_eq!(doc[CODEX_MODEL].as_str(), Some("gpt-6.3-astra"));
            assert!(codex_models_match(&[]));

            // Switching to a selection replaces it; back to "any model" restores it.
            apply("codex", "http://127.0.0.1:9787", "sk-asale-codex", &models(&["claude-opus-5"])).unwrap();
            assert!(!codex_models_match(&[]));
            apply("codex", "http://127.0.0.1:9787", "sk-asale-codex", &[]).unwrap();
            assert!(codex_models_match(&[]));
            assert!(crate::codex_catalog::alias_for("claude-opus-5").is_none(), "the selection's aliases are gone");
        });
    }

    #[test]
    fn codex_without_a_selection_keeps_a_users_own_catalog() {
        with_temp_home(|| {
            codex_stub(&["gpt-5.2"]);
            let paths = config_paths("codex");
            std::fs::create_dir_all(paths[0].parent().unwrap()).unwrap();
            std::fs::write(&paths[0], "model_catalog_json = \"/home/me/models.json\"\n").unwrap();
            crate::codex_catalog::set_market_models(&models(&["gpt-6.3-astra"])).unwrap();
            assert!(codex_models_match(&[]));
            apply("codex", "http://127.0.0.1:9787", "sk-asale-codex", &[]).unwrap();
            let doc = read_raw(&paths[0]).unwrap().parse::<toml_edit::DocumentMut>().unwrap();
            assert_eq!(doc[CODEX_CATALOG].as_str(), Some("/home/me/models.json"));
            assert!(!crate::codex_catalog::path().exists());
        });
    }

    #[test]
    fn codex_strip_leaves_users_own_provider_and_catalog() {
        with_temp_home(|| {
            let ours = crate::codex_catalog::path();
            let raw = format!(
                "model = \"claude-fable-5\"\nmodel_catalog_json = \"{}\"\nmodel_provider = \"asale\"\n\n[model_providers.asale]\nbase_url = \"http://x/v1\"\n\n[model_providers.openai]\nbase_url = \"https://api.openai.com/v1\"\n",
                ours.display()
            );
            let out = strip_codex_config(&raw).unwrap();
            assert!(!out.contains("model_providers.asale"), "asale block dropped");
            assert!(!out.contains("model_provider ="), "selection of asale dropped");
            assert!(!out.contains("model_catalog_json"), "our catalog dropped");
            assert!(!out.contains("model ="), "the model that came with our catalog dropped");
            assert!(out.contains("[model_providers.openai]"), "user's provider kept");

            // A catalog the user set up themselves, and the model that goes
            // with it, must survive untouched.
            let theirs = "model = \"gpt-5.2\"\nmodel_catalog_json = \"/home/me/models.json\"\nmodel_provider = \"asale\"\n";
            let out = strip_codex_config(theirs).unwrap();
            assert!(out.contains("model_catalog_json = \"/home/me/models.json\""));
            assert!(out.contains("model = \"gpt-5.2\""));
        });
    }

    #[test]
    fn request_paths_resolve_the_tool_by_prefix_then_by_dialect() {
        // Prefix wins: this is the case the dialect cannot decide.
        assert_eq!(for_request_path("/openclaw/v1/chat/completions"), Some("openclaw"));
        assert_eq!(for_request_path("/openclaw/v1/messages"), Some("openclaw"));
        // Hermes speaks the same OpenAI wire as OpenClaw and Codex — three
        // tools, one dialect, told apart only by this prefix.
        assert_eq!(for_request_path("/hermes/v1/chat/completions"), Some("hermes"));
        assert_eq!(strip_tool_prefix("/hermes/v1/chat/completions"), "/v1/chat/completions");
        // And opencode, which is the fourth on that dialect. `/chat/completions`
        // under its prefix is exactly what a real `opencode run` sends.
        assert_eq!(for_request_path("/opencode/v1/chat/completions"), Some("opencode"));
        assert_eq!(strip_tool_prefix("/opencode/v1/chat/completions"), "/v1/chat/completions");
        // Unprefixed keeps the old dialect inference, so existing configs work.
        assert_eq!(for_request_path("/v1/messages"), Some("claude"));
        assert_eq!(for_request_path("/v1/chat/completions"), Some("codex"));
        assert_eq!(for_request_path("/v1beta/models/x"), Some("gemini"));
        // A prefix we do not know names no tool — the caller refuses it.
        assert_eq!(for_request_path("/not-a-tool/v1/messages"), None);
        assert_eq!(for_request_path("/healthz"), None);

        assert_eq!(strip_tool_prefix("/openclaw/v1/chat/completions"), "/v1/chat/completions");
        assert_eq!(strip_tool_prefix("/openclaw/v1/models?x=1"), "/v1/models?x=1");
        assert_eq!(strip_tool_prefix("/v1/messages"), "/v1/messages", "nothing to strip");
        assert_eq!(strip_tool_prefix("/not-a-tool/v1/messages"), "/not-a-tool/v1/messages");
    }

    #[test]
    fn openclaw_adds_a_provider_and_restore_is_verbatim() {
        with_temp_home(|| {
            let path = primary_config_path("openclaw");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            // Shaped like the real file: a provider of the user's own, and an
            // agent already pointed at it.
            let original = r#"{
  "models": {"mode": "merge", "providers": {"qwen": {"baseUrl": "https://dashscope.aliyuncs.com/compatible-mode/v1", "api": "openai-completions"}}},
  "agents": {"defaults": {"workspace": "C:/ws", "model": {"primary": "qwen/qwen3.5-plus"}}},
  "tools": {"profile": "coding"}
}"#;
            std::fs::write(&path, original).unwrap();

            let backup = apply("openclaw", "http://127.0.0.1:9787", "sk-asale-oc", &models(&["claude-fable-5", "claude-opus-5"])).unwrap();

            let v = read_json(&path);
            let ours = &v["models"]["providers"][OPENCLAW_PROVIDER_ID];
            assert_eq!(ours["baseUrl"], "http://127.0.0.1:9787/openclaw/v1", "addressed under its own prefix");
            assert_eq!(ours["apiKey"], "sk-asale-oc");
            assert_eq!(ours["api"], "openai-completions");
            let ids: Vec<&str> = ours["models"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
            assert_eq!(ids, ["claude-fable-5", "claude-opus-5"], "market ids travel as themselves — no carrier slugs");
            assert_eq!(v["agents"]["defaults"]["model"]["primary"], "asale/claude-fable-5", "starts on the first bought model");
            assert!(v["models"]["providers"]["qwen"].is_object(), "the user's own provider survives");
            assert_eq!(v["agents"]["defaults"]["workspace"], "C:/ws", "unrelated settings survive");
            assert_eq!(v["tools"]["profile"], "coding");
            assert_eq!(current_base_url("openclaw").as_deref(), Some("http://127.0.0.1:9787/openclaw/v1"));
            assert!(points_at_proxy("openclaw"));

            restore("openclaw", &backup).unwrap();
            assert_eq!(read_raw(&path).unwrap(), original, "restore is byte-exact");
        });
    }

    #[test]
    fn openclaw_strip_keeps_what_the_user_configured() {
        let raw = r#"{
  "models": {"mode": "merge", "providers": {"asale": {"baseUrl": "http://x/openclaw/v1"}, "qwen": {"baseUrl": "https://q"}}},
  "agents": {"defaults": {"model": {"primary": "asale/claude-fable-5"}}}
}"#;
        let out = strip_openclaw(raw).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(v["models"]["providers"].get("asale").is_none(), "our block goes");
        assert!(v["models"]["providers"]["qwen"].is_object(), "theirs stays");
        assert!(v["agents"]["defaults"]["model"].get("primary").is_none(), "the selection of us goes with it");

        // A model the user picked since is theirs, not ours to remove.
        let theirs = r#"{"models": {"providers": {"asale": {}}}, "agents": {"defaults": {"model": {"primary": "qwen/qwen3.5-plus"}}}}"#;
        let v: Value = serde_json::from_str(&strip_openclaw(theirs).unwrap()).unwrap();
        assert_eq!(v["agents"]["defaults"]["model"]["primary"], "qwen/qwen3.5-plus");
    }

    /// The shape asserted here is the shape opencode 1.18.14 was *observed*
    /// accepting: written to `~/.config/opencode/opencode.json`, it shows up in
    /// `opencode models` and a real run sends
    /// `POST {baseURL}/chat/completions` with `Authorization: Bearer {apiKey}`.
    #[test]
    fn opencode_adds_a_provider_and_restore_is_verbatim() {
        with_temp_home(|| {
            let path = primary_config_path("opencode");
            assert!(
                path.ends_with("opencode/opencode.jsonc"),
                "config goes where opencode reads it, not %APPDATA%: {}",
                path.display()
            );
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let original = r#"{
  "$schema": "https://opencode.ai/config.json",
  "model": "anthropic/claude-sonnet-4",
  "provider": {"ollama": {"npm": "@ai-sdk/openai-compatible", "options": {"baseURL": "http://127.0.0.1:11434/v1"}}},
  "theme": "tokyonight"
}"#;
            std::fs::write(&path, original).unwrap();

            let backup = apply(
                "opencode",
                "http://127.0.0.1:9787",
                "sk-asale-ocode",
                &models(&["claude-fable-5", "gpt-5.5"]),
            )
            .unwrap();

            let v = read_json(&path);
            let ours = &v["provider"][OPENCODE_PROVIDER_ID];
            assert_eq!(ours["npm"], OPENCODE_NPM);
            assert_eq!(ours["options"]["baseURL"], "http://127.0.0.1:9787/opencode/v1", "own prefix");
            assert_eq!(ours["options"]["apiKey"], "sk-asale-ocode");
            let mut ids: Vec<&str> = ours["models"].as_object().unwrap().keys().map(String::as_str).collect();
            ids.sort_unstable();
            assert_eq!(ids, ["claude-fable-5", "gpt-5.5"], "market ids travel as themselves");
            assert_eq!(v["model"], "asale/claude-fable-5", "starts on the first bought model");
            assert!(v["provider"]["ollama"].is_object(), "the user's own provider survives");
            assert_eq!(v["theme"], "tokyonight", "unrelated settings survive");
            assert_eq!(current_base_url("opencode").as_deref(), Some("http://127.0.0.1:9787/opencode/v1"));
            assert!(points_at_proxy("opencode"));

            restore("opencode", &backup).unwrap();
            assert_eq!(read_raw(&path).unwrap(), original, "restore is byte-exact");
        });
    }

    /// Switching opencode on before picking a model wrote a config that named
    /// no provider, and `current_base_url` — which read the provider *out of*
    /// `model` — then answered "not pointed at us" over asale's own writing.
    /// The Buy page drew that as drift ("another program changed your config"),
    /// `reconcile_configs` rewrote the file on every poll, and the re-apply
    /// button could not clear either, because nothing was broken to begin with.
    #[test]
    fn opencode_with_nothing_picked_yet_is_not_drift() {
        with_temp_home(|| {
            let path = primary_config_path("opencode");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();

            apply("opencode", "http://127.0.0.1:9787", "sk-asale-ocode", &[]).unwrap();

            let v = read_json(&path);
            assert!(v.get("model").is_none(), "nothing picked, so nothing to start on");
            assert!(points_at_proxy("opencode"), "the file holds exactly what asale wrote");

            // The fallback reaches for our own block only while no model names a
            // provider. Once one does, that provider decides — a config the user
            // has since pointed elsewhere must still read as not in effect.
            let mut root = v.as_object().unwrap().clone();
            root.insert("model".into(), Value::String("ollama/llama4".into()));
            root["provider"].as_object_mut().unwrap().insert(
                "ollama".into(),
                serde_json::json!({ "options": { "baseURL": "http://127.0.0.1:11434/v1" } }),
            );
            std::fs::write(&path, serde_json::to_string_pretty(&Value::Object(root)).unwrap()).unwrap();
            assert!(!points_at_proxy("opencode"), "a model naming another provider wins");
        });
    }

    #[test]
    fn opencode_strip_keeps_what_the_user_configured() {
        let raw = r#"{
  "$schema": "https://opencode.ai/config.json",
  "model": "asale/claude-fable-5",
  "provider": {"asale": {"options": {"baseURL": "http://x/opencode/v1"}}, "ollama": {"options": {"baseURL": "http://y"}}},
  "theme": "tokyonight"
}"#;
        let out = strip_opencode(raw).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(v["provider"].get("asale").is_none(), "our block goes");
        assert!(v["provider"]["ollama"].is_object(), "theirs stays");
        assert!(v.get("model").is_none(), "the selection of us goes with it");
        assert_eq!(v["theme"], "tokyonight");

        // A model the user picked since is theirs, not ours to remove.
        let theirs = r#"{"model": "ollama/qwen3", "provider": {"asale": {}}}"#;
        let v: Value = serde_json::from_str(&strip_opencode(theirs).unwrap()).unwrap();
        assert_eq!(v["model"], "ollama/qwen3");

        // A file that is only the schema line we wrote is a husk of ours.
        assert!(
            strip_opencode(r#"{"$schema": "https://opencode.ai/config.json", "provider": {"asale": {}}}"#).is_none(),
            "nothing of the user's left → the file goes"
        );
    }

    /// The bug this guards, found by asking the real binary rather than the
    /// docs: opencode accepts both names, prefers `opencode.jsonc`, and writes
    /// a `.jsonc` stub of its own on first run. Targeting `opencode.json` on
    /// such a machine writes a file opencode reads second and ignores — a
    /// switch that reports success and does nothing.
    #[test]
    fn opencode_edits_the_file_opencode_actually_reads() {
        with_temp_home(|| {
            let dir = tool_dir("opencode");
            std::fs::create_dir_all(&dir).unwrap();

            // Nothing yet → create the name opencode itself creates.
            assert!(primary_config_path("opencode").ends_with("opencode.jsonc"));

            // Only the plain name exists → edit that one, rather than create a
            // second file that would take precedence over the user's.
            std::fs::write(dir.join("opencode.json"), "{}").unwrap();
            assert!(primary_config_path("opencode").ends_with("opencode.json"));

            // Both exist → the one opencode actually reads wins.
            std::fs::write(dir.join("opencode.jsonc"), "{}").unwrap();
            assert!(primary_config_path("opencode").ends_with("opencode.jsonc"));
        });
    }

    #[test]
    fn opencode_refuses_a_config_it_would_strip_comments_from() {
        with_temp_home(|| {
            let path = primary_config_path("opencode");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let commented = "{\n  // my own notes\n  \"theme\": \"tokyonight\"\n}\n";
            std::fs::write(&path, commented).unwrap();

            let err = apply("opencode", "http://127.0.0.1:9787", "sk-1", &models(&["claude-fable-5"]))
                .expect_err("a commented .jsonc must not be silently rewritten");
            assert!(format!("{err:#}").contains("not plain JSON"), "{err:#}");
            assert_eq!(read_raw(&path).unwrap(), commented, "and it is left exactly as it was");

            // Nor may a later restore delete it as "nothing of the user's left".
            strip_all("opencode").unwrap();
            assert_eq!(read_raw(&path).unwrap(), commented, "still theirs after a strip");
        });
    }

    #[test]
    fn opencode_apply_creates_a_usable_file_and_restore_removes_it() {
        with_temp_home(|| {
            let path = primary_config_path("opencode");
            let backup = apply("opencode", "http://127.0.0.1:9787", "sk-1", &models(&["claude-fable-5"])).unwrap();
            assert!(!backup.had_existing());
            assert!(read_json(&path)["provider"]["asale"].is_object());
            restore("opencode", &backup).unwrap();
            assert!(read_raw(&path).is_none(), "file removed since it never existed");
        });
    }

    #[test]
    fn openclaw_apply_creates_a_usable_file_and_restore_removes_it() {
        with_temp_home(|| {
            let path = primary_config_path("openclaw");
            let backup = apply("openclaw", "http://127.0.0.1:9787", "sk-1", &models(&["claude-fable-5"])).unwrap();
            assert!(!backup.had_existing());
            assert!(read_json(&path)["models"]["providers"]["asale"].is_object());
            restore("openclaw", &backup).unwrap();
            assert!(read_raw(&path).is_none(), "file removed since it never existed");
        });
    }

    /// Shaped like the real `cli-config.yaml.example`: a commented `model:`
    /// block, and a *second* `base_url` under another section.
    const HERMES_YAML: &str = "\
# Hermes config
model:
  # Default model to use
  default: \"anthropic/claude-opus-4.6\"

  # Inference provider selection
  provider: \"auto\"
  base_url: \"https://openrouter.ai/api/v1\"

  # context_length: 131072

auxiliary:
  compression:
    model: \"glm-4.7\"
    base_url: https://api.z.ai/api/coding/paas/v4
";

    #[test]
    fn hermes_edits_only_its_own_block_and_keeps_every_comment() {
        with_temp_home(|| {
            let path = primary_config_path("hermes");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, HERMES_YAML).unwrap();

            let backup = apply("hermes", "http://127.0.0.1:9787", "sk-asale-h", &models(&["gpt-5.6-terra"])).unwrap();
            let out = read_raw(&path).unwrap();

            assert_eq!(yaml_block_get(&out, "model", "provider").as_deref(), Some("custom"));
            assert_eq!(yaml_block_get(&out, "model", "base_url").as_deref(), Some("http://127.0.0.1:9787/hermes/v1"));
            assert_eq!(yaml_block_get(&out, "model", "api_key").as_deref(), Some("sk-asale-h"));
            assert_eq!(yaml_block_get(&out, "model", "default").as_deref(), Some("gpt-5.6-terra"));
            assert!(points_at_proxy("hermes"));

            // The other section's `base_url` is a different setting entirely.
            assert!(
                out.contains("base_url: https://api.z.ai/api/coding/paas/v4"),
                "an edit that is not block-scoped repoints a section nobody asked about"
            );
            for comment in ["# Hermes config", "# Default model to use", "# context_length: 131072"] {
                assert!(out.contains(comment), "lost comment {comment:?}");
            }

            restore("hermes", &backup).unwrap();
            assert_eq!(read_raw(&path).unwrap(), HERMES_YAML, "restore is byte-exact");
        });
    }

    #[test]
    fn a_config_hermes_cannot_parse_is_reported_not_written_into() {
        with_temp_home(|| {
            let path = primary_config_path("hermes");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            // An env-file line in a YAML document. Hermes answers this by
            // discarding the *entire* file and running on its defaults, so
            // anything written under it takes effect nowhere.
            let broken = "# mine\nMY_FLAG=1\n\nmodel:\n  provider: \"zai\"\n";
            std::fs::write(&path, broken).unwrap();

            let err = apply("hermes", "http://127.0.0.1:9787", "sk-asale-h", &models(&["gpt-5.6-terra"]))
                .expect_err("must refuse rather than write into a file the tool ignores");
            assert!(err.to_string().contains("not valid YAML"), "got: {err}");
            assert_eq!(read_raw(&path).as_deref(), Some(broken), "the file is left exactly as it was");

            // And it must not read as configured either: a `base_url` sitting in
            // a document Hermes never parses points the agent nowhere. Claiming
            // otherwise is how the switch reported "in effect" over a config
            // that had been falling back to defaults.
            let with_our_url = format!("{broken}  base_url: \"{}\"\n", proxy_base_for("hermes"));
            std::fs::write(&path, &with_our_url).unwrap();
            assert!(!points_at_proxy("hermes"), "an unparseable config is not in effect");
        });
    }

    /// What the buy switch asks before it applies, so the refusal above can be
    /// shown in the user's own language instead of `apply`'s English prose.
    #[test]
    fn config_writability_matches_what_apply_will_accept() {
        with_temp_home(|| {
            let path = primary_config_path("hermes");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();

            assert!(config_is_writable("hermes"), "a file apply would create counts as writable");

            std::fs::write(&path, "# mine\nMY_FLAG=1\n").unwrap();
            assert!(!config_is_writable("hermes"));

            std::fs::write(&path, "# mine\nmodel:\n  provider: \"zai\"\n").unwrap();
            assert!(config_is_writable("hermes"));

            // No other tool has a parse gate; answering no for one would lock
            // its switch out with a message about YAML it does not even use.
            for tool in TOOLS.iter().filter(|t| **t != "hermes") {
                assert!(config_is_writable(tool), "{tool} has no such rule");
            }
        });
    }

    #[test]
    fn yaml_editability_admits_real_documents_and_rejects_env_lines() {
        // Block scalars are free text: none of their lines are mappings, and
        // rejecting a config for them would lock the switch out of a valid file.
        assert!(yaml_is_editable("model:\n  prompt: |\n    hello world\n    MY_FLAG=1\n  default: x\n"));
        assert!(yaml_is_editable("---\n# c\nlist:\n  - one\n  - two\n"));
        assert!(yaml_is_editable(""));
        assert!(!yaml_is_editable("MY_FLAG=1\n"));
        assert!(!yaml_is_editable("model:\n  provider: x\nSTRAY\n"));
    }

    #[test]
    fn hermes_strip_only_touches_a_config_still_pointed_at_us() {
        with_temp_home(|| {
            let ours = yaml_block_set(
                HERMES_YAML,
                "model",
                &[("base_url", &proxy_base_for("hermes")), ("api_key", "sk-asale-h")],
            );
            let out = strip_hermes(&ours).unwrap();
            assert!(yaml_block_get(&out, "model", "base_url").is_none(), "our endpoint goes");
            assert!(yaml_block_get(&out, "model", "api_key").is_none(), "and the key with it");
            assert!(out.contains("# Default model to use"), "comments survive the strip too");
            assert!(out.contains("base_url: https://api.z.ai/api/coding/paas/v4"), "the other block is untouched");

            // Repointed by the user since: not ours to edit any more.
            assert_eq!(strip_hermes(HERMES_YAML).as_deref(), Some(HERMES_YAML));
        });
    }

    #[test]
    fn hermes_config_asale_created_is_removed_again() {
        with_temp_home(|| {
            let path = primary_config_path("hermes");
            assert!(read_raw(&path).is_none(), "nothing here to begin with");

            let backup = apply("hermes", "http://127.0.0.1:9787", "sk-1", &models(&["gpt-5.6-terra"])).unwrap();
            assert!(!backup.had_existing());
            assert!(points_at_proxy("hermes"), "a config was created and is in effect");

            restore("hermes", &backup).unwrap();
            assert!(read_raw(&path).is_none(), "the file asale created goes with the switch");
        });
    }

    #[test]
    fn an_empty_block_is_dropped_but_a_documented_one_is_kept() {
        assert_eq!(yaml_drop_empty_block("model:\n", "model"), "");
        assert_eq!(yaml_drop_empty_block("other: 1\nmodel:\n\n", "model"), "other: 1\n");
        // The user's own comment is content — the block stays.
        let documented = "model:\n  # set provider here\n";
        assert_eq!(yaml_drop_empty_block(documented, "model"), documented);
    }

    #[test]
    fn yaml_block_editing_handles_the_awkward_shapes() {
        // A key absent from the block is inserted into it, not appended to the
        // file — where it would belong to whatever section came last.
        let out = yaml_block_set(HERMES_YAML, "model", &[("api_key", "k")]);
        let model_block: Vec<&str> = out
            .lines()
            .skip_while(|l| !l.starts_with("model:"))
            .skip(1)
            .take_while(|l| !l.starts_with("auxiliary:"))
            .collect();
        assert!(model_block.iter().any(|l| l.trim() == "api_key: \"k\""), "landed outside its block: {model_block:?}");

        // A name that merely starts with the key is not the key.
        let raw = "model:\n  base_url_fallback: \"x\"\n";
        assert_eq!(yaml_block_get(raw, "model", "base_url"), None);
        let out = yaml_block_set(raw, "model", &[("base_url", "y")]);
        assert!(out.contains("base_url_fallback: \"x\""), "clobbered a longer name");
        assert!(out.contains("base_url: \"y\""));

        // A missing section (and an empty file) is created.
        let out = yaml_block_set("other: 1\n", "model", &[("provider", "custom")]);
        assert_eq!(yaml_block_get(&out, "model", "provider").as_deref(), Some("custom"));
        assert!(out.starts_with("other: 1"), "the existing document is kept");
        assert_eq!(yaml_block_get(&yaml_block_set("", "model", &[("provider", "custom")]), "model", "provider").as_deref(), Some("custom"));

        // Commented-out keys are documentation, not settings.
        let raw = "model:\n  # provider: \"auto\"\n";
        assert_eq!(yaml_block_get(raw, "model", "provider"), None);
        let out = yaml_block_set(raw, "model", &[("provider", "custom")]);
        assert!(out.contains("# provider: \"auto\""), "the comment is still there");
        assert_eq!(yaml_block_get(&out, "model", "provider").as_deref(), Some("custom"));

        // Values with characters YAML would otherwise read as syntax.
        let out = yaml_block_set("", "model", &[("api_key", "a\"b\\c#d")]);
        assert_eq!(yaml_block_get(&out, "model", "api_key").as_deref(), Some("a\"b\\c#d"));
        // An unquoted value with a trailing comment reads as the value only.
        assert_eq!(yaml_block_get("model:\n  provider: auto # why\n", "model", "provider").as_deref(), Some("auto"));
    }

    #[test]
    fn strip_dotenv_keeps_the_users_lines() {
        assert_eq!(
            strip_dotenv("GOOGLE_GEMINI_BASE_URL=http://x\nOTHER=1\n", &[GEMINI_BASE_URL]).unwrap(),
            "OTHER=1\n"
        );
        assert!(strip_dotenv("GOOGLE_GEMINI_BASE_URL=http://x\n", &[GEMINI_BASE_URL]).is_none());
    }

    // ── DeepSeek Harness ───────────────────────────────────────────────────

    /// A settings file with another provider already configured — the case that
    /// decides whether this switch is safe to turn on at all.
    const DSH_THEIRS: &str = "\
llm-pi-ai:
  providers:
    # their company gateway
    my-gateway:
      apiKeyEnv: GATEWAY_API_KEY
      api: openai-completions
      baseURL: https://gateway.example/v1
      models:
        - id: legacy-chat

llm-deepseek:
  reasoningEffort: high
";

    #[test]
    fn dsh_switch_writes_a_route_and_leaves_every_other_one_alone() {
        with_temp_home(|| {
            let paths = config_paths("dsh");
            let (settings, creds) = (&paths[0], &paths[1]);
            std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
            std::fs::write(settings, DSH_THEIRS).unwrap();

            let backup = apply("dsh", "http://127.0.0.1:9787", "sk-asale-dsh", &["gpt-5.5".into()])
                .unwrap();
            let after = read_raw(settings).unwrap();

            // Ours is there, addressed under its own prefix.
            assert_eq!(
                current_base_url("dsh").as_deref(),
                Some(proxy_base_for("dsh").as_str())
            );
            assert!(points_at_proxy("dsh"));
            // Quoted, as `yaml_scalar` writes every value: a model id is a
            // plain string and must not be read as a YAML float or date.
            assert!(after.contains(r#"- id: "gpt-5.5""#), "got:\n{after}");
            // The two compat switches, without which a reasoning model's
            // system prompt arrives as an ordinary message.
            assert!(after.contains("supportsDeveloperRole: false"));
            assert!(after.contains("maxTokensField: max_tokens"));

            // Theirs is untouched, comment included.
            assert!(after.contains("# their company gateway"));
            assert!(after.contains("apiKeyEnv: GATEWAY_API_KEY"));
            assert_eq!(
                yaml_path_get(&after, &[DSH_SECTION, "providers", "my-gateway"], "baseURL")
                    .as_deref(),
                Some("https://gateway.example/v1")
            );
            assert!(after.contains("reasoningEffort: high"), "a sibling section survives");

            // The secret went to the credentials document, never to settings.
            assert!(!after.contains("sk-asale-dsh"), "settings must hold a reference, not a key");
            let c = read_raw(creds).unwrap();
            assert!(c.contains(&format!(r#"{DSH_KEY_ENV}: "sk-asale-dsh""#)), "got:\n{c}");
            assert!(c.contains("version: 1"), "the store rejects an unversioned document");

            restore("dsh", &backup).unwrap();
            assert_eq!(read_raw(settings).unwrap(), DSH_THEIRS, "restore is byte-exact");
            assert!(read_raw(creds).is_none(), "a credentials file we created is removed");
        });
    }

    /// Turning the switch off on a machine where the file was already there has
    /// to leave the user's own credentials in place.
    #[test]
    fn dsh_strip_takes_only_our_own_key() {
        let doc = format!(
            "version: 1\n\nrefs:\n  DEEPSEEK_API_KEY: sk-theirs\n  {DSH_KEY_ENV}: sk-ours\n"
        );
        let out = strip_dsh_credentials(&doc).expect("their key still makes this a real document");
        assert!(out.contains("DEEPSEEK_API_KEY: sk-theirs"));
        assert!(!out.contains(DSH_KEY_ENV));

        // Ours alone: nothing of theirs is left, so the file goes.
        let only_ours = format!("version: 1\n\nrefs:\n  {DSH_KEY_ENV}: sk-ours\n");
        assert!(strip_dsh_credentials(&only_ours).is_none());
    }

    /// Re-applying must not accumulate. The route is rewritten whole, so a
    /// model dropped from the selection leaves with it.
    #[test]
    fn dsh_reapply_replaces_the_route_rather_than_merging_into_it() {
        with_temp_home(|| {
            let settings = &config_paths("dsh")[0];
            apply("dsh", "http://127.0.0.1:9787", "t", &["a-model".into(), "b-model".into()])
                .unwrap();
            apply("dsh", "http://127.0.0.1:9787", "t", &["b-model".into()]).unwrap();
            let after = read_raw(settings).unwrap();
            assert!(!after.contains("a-model"), "a deselected model must not survive");
            assert_eq!(after.matches("baseURL:").count(), 1, "one route, written once");
        });
    }

    /// An empty selection installs the route with no `models` key at all —
    /// never an empty list, which this document's reader rejects outright,
    /// taking every other provider down with it.
    #[test]
    fn dsh_empty_selection_omits_the_model_list() {
        with_temp_home(|| {
            let settings = &config_paths("dsh")[0];
            apply("dsh", "http://127.0.0.1:9787", "t", &[]).unwrap();
            let after = read_raw(settings).unwrap();
            assert!(after.contains("api: openai-completions"));
            assert!(!after.contains("models:"), "no key beats an empty one here");
        });
    }

    /// The nested walk must not wander into a same-named key under a different
    /// parent — `providers:` is an ordinary word in this file.
    #[test]
    fn dsh_path_walk_stays_inside_its_own_section() {
        let doc = "\
other:
  providers:
    asale:
      baseURL: https://not-ours.example
llm-pi-ai:
  providers:
    asale:
      baseURL: https://ours.example
";
        assert_eq!(
            yaml_path_get(doc, &[DSH_SECTION, "providers", DSH_ROUTE], "baseURL").as_deref(),
            Some("https://ours.example")
        );
        let stripped = yaml_path_remove(doc, &[DSH_SECTION, "providers", DSH_ROUTE]);
        assert!(stripped.contains("https://not-ours.example"), "the other section is not ours");
        assert!(!stripped.contains("https://ours.example"));
    }
}

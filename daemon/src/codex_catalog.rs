//! The model catalog Codex shows in its picker.
//!
//! Codex does not ask a provider which models it serves — no `/v1/models` call
//! is ever made. Its picker is fed by a catalog compiled into the binary
//! (`codex debug models`), which is why a model bought on asale would otherwise
//! never appear in the ChatGPT app's model list no matter what the buy page is
//! set to. The one supported override is the `model_catalog_json` config key:
//! a path to a JSON document that *replaces* the built-in catalog wholesale.
//!
//! ## Why most entries wear OpenAI's slugs
//!
//! Overriding the catalog is only half the battle. The ChatGPT desktop app's
//! renderer takes the list its own app-server just returned and filters it
//! *again*. That filter reads (deminified from the shipped bundle):
//!
//! ```js
//! additionalAvailableModels?.has(m.model) === true ||
//!   (m.model !== "codex-auto-review" &&
//!     (useHiddenModels && !isCustomModelProvider && authMethod !== "amazonBedrock"
//!       ? availableModels.has(m.model)   // ← allowlist from OpenAI's servers
//!       : !m.hidden))                    // ← everything the catalog lists
//! ```
//!
//! `availableModels` is an allowlist of slugs delivered from OpenAI's servers
//! (a Statsig dynamic config carrying `available_models` / `use_hidden_models`),
//! and a slug the market invented is not on it — the picker drops it and the
//! composer falls back to "Custom" (upstream bug openai/codex#19694). But that
//! branch is only taken when the config has *no* custom provider, and asale
//! always writes one (`model_provider = "asale"` plus the matching
//! `[model_providers.asale]`, which is exactly what the app tests for). With
//! the switch on, the app is therefore in the `!m.hidden` branch: it lists
//! whatever our catalog lists, invented slugs included.
//!
//! We still hand out native slugs first, because that path needs no such
//! reasoning — a rewritten native entry is browsable on any build, allowlist or
//! not — and only synthesize entries once the natives run out. So each selected
//! model is published as, in order of preference:
//!   1. *itself*, when the market id is already a native slug (`gpt-5.6-sol`);
//!   2. a **carrier** — a native entry rewritten in place, slug kept as
//!      `gpt-5.5`, display name becoming the model the user bought;
//!   3. a **synthesized** entry: a native one cloned under the market id as its
//!      slug, which only the custom-provider branch above will show.
//!
//! The slug → market model mapping is recorded in [`aliases_path`] so the local
//! proxy can translate requests back on the way out (see `proxy::buy_gate`).
//! Every entry not carrying a selected model is forced to `visibility: "hide"`,
//! so the app's internal lookups (auto-review and friends) still resolve while
//! the picker stops offering models the market cannot serve.
//!
//! Rewriting rather than hand-authoring matters for a second reason: the entry
//! schema is large (~30 fields, including the harness prompt) and unversioned.
//! If no codex binary can be found to dump the native catalog, we write no
//! catalog at all and leave the picker alone — `model` in config.toml still
//! points at the bought model, so the switch works, it just is not browsable.
//!
//! ## With no selection ("any model")
//!
//! The native catalog is kept exactly as Codex ships it, and the market's
//! newest OpenAI releases the installed Codex does not know yet are added as
//! synthesized entries, listed first (see [`write_unrestricted`]). Without
//! that, a release newer than the user's Codex — `gpt-6.3-astra` on 0.177 —
//! could be bought but never picked. The buy page records the market list
//! ([`set_market_models`]); a change in it reads as drift and is re-applied.

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long `codex debug models` may take before we give up on it.
const DUMP_TIMEOUT: Duration = Duration::from_secs(20);

fn home() -> PathBuf {
    crate::state::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// Every path here derives from `$HOME`, which is process-global: tests that
/// repoint it — or that read what lives under it, like [`alias_for`] — hold
/// this so they cannot see each other's sandbox.
#[cfg(test)]
pub(crate) static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Where the generated catalog lives. Kept in asale's own directory, not in
/// `~/.codex`, so a restore never has to guess whether a file there was ours.
pub fn path() -> PathBuf {
    home().join(".asale").join("codex-models.json")
}

/// Where the slug → market model mapping lives, beside the catalog it belongs
/// to. Written and removed with it, never separately.
pub fn aliases_path() -> PathBuf {
    home().join(".asale").join("codex-aliases.json")
}

/// Where the Codex build the catalog was generated from is recorded.
///
/// The entry schema is unversioned, and Codex refuses to start *at all* when
/// `model_catalog_json` names a document it cannot deserialize — one added
/// field upstream and every Codex command dies on
/// `missing field ... at line N`, the model picker and the `debug models` dump
/// we would rebuild from included. Stamped in a file of our own rather than
/// inside the catalog, whose shape is Codex's to define.
fn version_path() -> PathBuf {
    home().join(".asale").join("codex-version")
}

/// The OpenAI models the market currently offers as defaults, as the buy page
/// last saw them (see [`set_market_models`]). With no buy selection ("any
/// model") the catalog is Codex's own plus whichever of these it lacks — a
/// release newer than the installed Codex would otherwise never be pickable.
fn market_path() -> PathBuf {
    home().join(".asale").join("codex-market.json")
}

/// The market list the "any model" catalog on disk was generated from. Kept
/// apart from [`market_path`] so a market change reads as drift.
fn applied_path() -> PathBuf {
    home().join(".asale").join("codex-market-applied.json")
}

fn read_list(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Whether the current files were written for "any model" (rather than for a
/// selection, or not at all).
pub fn unrestricted_applied() -> bool {
    applied_path().exists()
}

/// Record the market's current OpenAI models. Written only when they changed,
/// since this runs on every Buy-page poll. Returns whether anything changed.
pub fn set_market_models(models: &[String]) -> Result<bool> {
    if read_list(&market_path()) == models && market_path().exists() {
        return Ok(false);
    }
    write_atomic(&market_path(), &serde_json::to_string(models)?)?;
    Ok(true)
}

/// The installed Codex builds, as they identify themselves. `--version` reads
/// no config, so it still answers when the catalog is the broken thing.
fn installed_version() -> String {
    codex_binaries()
        .iter()
        .filter_map(|bin| codex_command(bin).arg("--version").output().ok())
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .collect::<Vec<_>>()
        .join("|")
}

/// Was the catalog on disk generated by the Codex that is installed now?
///
/// `false` means Codex is about to reject it — or already is — and the config
/// has to be re-applied before it will run again.
pub fn matches_installed_codex() -> bool {
    if !path().exists() {
        return true;
    }
    std::fs::read_to_string(version_path()).unwrap_or_default() == installed_version()
}

/// A catalog that was generated, and what config.toml has to say about it.
pub struct Generated {
    /// The document to point `model_catalog_json` at.
    pub path: PathBuf,
    /// The slug to put in `model` — the carrier of the first selected model,
    /// *not* the market model id, since that is what Codex will send us.
    pub start_slug: String,
}

/// Generate the catalog for `models` (market model ids, in picker order).
///
/// `Ok(None)` means no catalog could be built — the caller must then leave
/// `model_catalog_json` unset rather than pointing Codex at a file we could not
/// validate.
pub fn write(models: &[String]) -> Result<Option<Generated>> {
    if models.is_empty() {
        return Ok(None);
    }
    let Some(native) = native_catalog() else {
        tracing::warn!("no codex binary found to dump a model catalog; the picker will not list asale models");
        return Ok(None);
    };
    let publish = assign(&native, models);
    // `assign` gives every model a slug, so this only trips on a catalog with
    // no entry at all to clone — in which case there is nothing to publish.
    let Some(start_slug) = publish.first().map(|(slug, _)| slug.clone()) else {
        tracing::warn!("codex model catalog has no entry that can carry a market model");
        return Ok(None);
    };
    // slug → the model it publishes, and the picker position it takes.
    let order: BTreeMap<&str, (usize, &str)> = publish
        .iter()
        .enumerate()
        .map(|(i, (slug, model))| (slug.as_str(), (i, model.as_str())))
        .collect();

    let mut entries: Vec<Value> = Vec::new();
    for m in native.iter() {
        match order.get(slug_of(m)) {
            Some((i, model)) => entries.push(carrier(m.clone(), model, *i)),
            None => entries.push(hidden(m.clone())),
        }
    }
    // Whatever no native entry could publish gets one cloned for it, so the
    // schema (~30 fields, harness prompt included) is never hand-authored.
    let native_slugs: Vec<&str> = native.iter().map(slug_of).collect();
    for (i, (slug, model)) in publish.iter().enumerate() {
        if native_slugs.contains(&slug.as_str()) {
            continue;
        }
        let Some(t) = template(&native) else { break };
        let mut e = t.clone();
        if let Some(o) = e.as_object_mut() {
            o.insert("slug".into(), json!(slug));
        }
        entries.push(carrier(e, model, i));
    }

    let assigned: BTreeMap<&str, &str> =
        publish.iter().map(|(slug, model)| (slug.as_str(), model.as_str())).collect();
    let target = path();
    write_atomic(&target, &serde_json::to_string_pretty(&json!({ "models": entries }))?)?;
    write_atomic(
        &aliases_path(),
        &serde_json::to_string_pretty(&Value::Object(
            assigned.iter().map(|(s, m)| ((*s).to_string(), json!(m))).collect::<Map<_, _>>(),
        ))?,
    )?;
    // Stamped last: a catalog with no stamp beside it reads as stale, which
    // costs one rebuild rather than leaving Codex unable to start.
    write_atomic(&version_path(), &installed_version())?;
    // This catalog is a selection's, not the "any model" one.
    let _ = std::fs::remove_file(applied_path());
    Ok(Some(Generated { path: target, start_slug }))
}

/// Generate the catalog for "any model": every native entry exactly as Codex
/// ships it, plus an entry for each market model (see [`set_market_models`])
/// the installed Codex does not know yet, listed first.
///
/// `Ok(None)` means there is nothing to point Codex at — no market models on
/// record, or no codex binary to dump the native catalog from. Either way the
/// market list is stamped as applied, so the drift check does not retry a
/// 20-second dump on every poll; a Codex upgrade or a market change still does.
pub fn write_unrestricted() -> Result<Option<PathBuf>> {
    let market = read_list(&market_path());
    let built = if market.is_empty() { None } else { unrestricted_entries(native_catalog(), &market) };
    let Some((entries, extras)) = built else {
        write_atomic(&applied_path(), &serde_json::to_string(&market)?)?;
        return Ok(None);
    };
    let target = path();
    write_atomic(&target, &serde_json::to_string_pretty(&json!({ "models": entries }))?)?;
    // Each added slug *is* the market id, so the proxy has nothing to translate;
    // the identity entries only replace whatever a selection left behind.
    write_atomic(
        &aliases_path(),
        &serde_json::to_string_pretty(&Value::Object(
            extras.iter().map(|m| (m.clone(), json!(m))).collect::<Map<_, _>>(),
        ))?,
    )?;
    write_atomic(&version_path(), &installed_version())?;
    write_atomic(&applied_path(), &serde_json::to_string(&market)?)?;
    Ok(Some(target))
}

/// The "any model" entries and the market ids that had to be added. Natives
/// keep everything but their priority, which moves down past the additions so
/// the newest releases head the picker.
fn unrestricted_entries(native: Option<Vec<Value>>, market: &[String]) -> Option<(Vec<Value>, Vec<String>)> {
    let native = native?;
    let template = template(&native)?.clone();
    let extras: Vec<String> = market.iter()
        .filter(|m| !native.iter().any(|n| slug_of(n) == m.as_str()))
        .cloned().collect();
    let shift = extras.len() as i64;
    let mut entries: Vec<Value> = extras.iter().enumerate().map(|(i, model)| {
        let mut e = template.clone();
        if let Some(o) = e.as_object_mut() {
            o.insert("slug".into(), json!(model));
        }
        carrier(e, model, i)
    }).collect();
    entries.extend(native.into_iter().map(|mut n| {
        if let Some(p) = n.get("priority").and_then(Value::as_i64) {
            n["priority"] = json!(p + shift);
        }
        n
    }));
    Some((entries, extras))
}

/// The market model a slug Codex asked for stands for, if it is one of ours.
///
/// Read straight off disk on every call rather than cached: the file is a few
/// hundred bytes, it is read once per proxied request (which is about to spend
/// seconds upstream anyway), and going back to the file is what guarantees the
/// mapping can never drift from the catalog sitting next to it.
pub fn alias_for(slug: &str) -> Option<String> {
    if slug.is_empty() {
        return None;
    }
    let raw = std::fs::read_to_string(aliases_path()).ok()?;
    serde_json::from_str::<Value>(&raw).ok()?.get(slug)?.as_str().map(String::from)
}

/// Drop the generated catalog and its alias table. Called when the switch goes
/// off, so nothing we wrote outlives the switch.
pub fn remove() {
    let _ = std::fs::remove_file(path());
    let _ = std::fs::remove_file(aliases_path());
    let _ = std::fs::remove_file(version_path());
    let _ = std::fs::remove_file(applied_path());
}

/// Does this config value point at the catalog we generate? Used by the
/// restore path to strip only our own `model_catalog_json`.
pub fn is_ours(value: &str) -> bool {
    Path::new(value) == path()
}

// ── native catalog ─────────────────────────────────────────────────────────

/// Every Codex install on this machine, most specific first. The ChatGPT app
/// bundles its own; standalone CLIs (npm, nvm, Homebrew, …) may sit beside it,
/// often at a different version. *All* of them read the same
/// `~/.codex/config.toml`, so the one catalog we write has to deserialize under
/// each — which is why every install is found, not just the first.
///
/// `$PATH` alone is not enough: the daemon launched by the desktop app gets
/// the bare GUI path (`/usr/bin:/bin:…`), which reaches neither nvm nor
/// Homebrew, so the usual install locations are searched too.
fn codex_binaries() -> Vec<PathBuf> {
    // Escape hatch for an install we do not know about (and what the tests
    // point at, so they never depend on a codex being installed).
    if let Ok(explicit) = std::env::var("ASALE_CODEX_BIN") {
        return std::env::split_paths(&explicit).collect();
    }
    let mut candidates = bundled_binaries(Path::new("/Applications"));
    if let Ok(path) = std::env::var("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|dir| dir.join("codex")));
    }
    candidates.extend(well_known_dirs(&home()).into_iter().map(|dir| dir.join("codex")));
    dedup_installs(candidates)
}

/// Where standalone CLIs usually land, for when `$PATH` does not say.
fn well_known_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    // One bin dir per installed node under nvm; newest name last is fine —
    // order only decides which dump is the base, and every one is merged.
    if let Ok(entries) = std::fs::read_dir(home.join(".nvm/versions/node")) {
        let mut nodes: Vec<PathBuf> = entries.flatten().map(|e| e.path().join("bin")).collect();
        nodes.sort();
        dirs.extend(nodes);
    }
    dirs.extend(
        [
            ".volta/bin",
            "Library/pnpm",
            ".bun/bin",
            ".local/bin",
            ".npm-global/bin",
            ".cargo/bin",
        ]
        .iter()
        .map(|d| home.join(d)),
    );
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].iter().map(PathBuf::from));
    dirs
}

/// Existing files only (a dangling symlink is no install), each install once
/// however many paths lead to it.
fn dedup_installs(candidates: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    candidates
        .into_iter()
        .filter(|c| c.is_file())
        .filter(|c| seen.insert(std::fs::canonicalize(c).unwrap_or_else(|_| c.clone())))
        .collect()
}

/// A `Command` for a codex binary that also runs under the GUI `$PATH`.
///
/// npm's `codex` is a node script (`#!/usr/bin/env node`); with the bare GUI
/// path `env` cannot find node and the run fails before Codex says anything.
/// The binary's own directory is where nvm/volta/Homebrew put node beside it.
fn codex_command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    if let Some(dir) = bin.parent() {
        let mut path = vec![dir.to_path_buf()];
        if let Some(existing) = std::env::var_os("PATH") {
            path.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(path) {
            cmd.env("PATH", joined);
        }
    }
    cmd
}

/// Prefer the desktop CLI over a potentially older npm installation.
fn bundled_binaries(applications: &Path) -> Vec<PathBuf> {
    ["ChatGPT.app", "Codex.app"]
        .into_iter()
        .flat_map(|app| {
            [
                "Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex",
                "Contents/Resources/codex-cli/bin/codex",
                "Contents/Resources/codex",
            ]
            .into_iter()
            .map(move |relative| applications.join(app).join(relative))
        })
        .filter(|candidate| candidate.is_file())
        .collect()
}

/// A nonempty buy selection needs both the catalog pointer and its alias map.
///
/// An empty one ("any model") matches when a catalog of the user's own is
/// configured (never ours to touch), or when the current market list has been
/// applied: through our catalog, or — when there was nothing to add — with
/// none at all.
pub fn selection_matches(models: &[String], configured_path: Option<&str>) -> bool {
    if models.is_empty() {
        if configured_path.is_some_and(|p| !is_ours(p)) {
            return true;
        }
        let ours = configured_path.is_some_and(is_ours);
        let market = read_list(&market_path());
        if market.is_empty() {
            return !ours;
        }
        return applied_path().exists()
            && read_list(&applied_path()) == market
            && (ours || !path().exists());
    }
    if !configured_path.is_some_and(is_ours) {
        return false;
    }
    let Some(entries) = std::fs::read_to_string(path()).ok().and_then(|s| parse_models(&s)) else {
        return false;
    };
    let aliases = std::fs::read_to_string(aliases_path()).ok()
        .and_then(|s| serde_json::from_str::<BTreeMap<String, String>>(&s).ok());
    let Some(aliases) = aliases else { return false };
    let mut listed: Vec<&Value> = entries.iter()
        .filter(|entry| entry["visibility"] == "list").collect();
    listed.sort_by_key(|entry| entry["priority"].as_i64().unwrap_or(i64::MAX));
    let selected: Option<Vec<&String>> = listed.iter()
        .map(|entry| aliases.get(slug_of(entry))).collect();
    selected.is_some_and(|selected| selected.iter().map(|s| s.as_str()).eq(models.iter().map(String::as_str)))
}

/// `codex debug models` → the built-in model entries.
///
/// Run against a scratch `CODEX_HOME`: the user's own config is mid-rewrite
/// when this is called, and a config Codex refuses to parse (which is exactly
/// the state an older asale build leaves behind) would take the dump with it.
/// It also keeps the dump native — our own `model_catalog_json` is not in
/// scope there, so re-applying never feeds a previous generation back in.
///
/// Every install is dumped, not just the first: the most specific one supplies
/// the entries, and the others only add the fields *they* insist on (see
/// [`backfill`]). Without that, a catalog dumped from the desktop app's newer
/// Codex lacked `supports_parallel_tool_calls`, which an older npm Codex
/// requires — and that Codex then refused to start at all.
fn native_catalog() -> Option<Vec<Value>> {
    let scratch = std::env::temp_dir().join(format!("asale-codex-catalog-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&scratch);
    let out_path = scratch.join("models.json");

    let mut base: Option<Vec<Value>> = None;
    for bin in codex_binaries() {
        let Some(models) = dump_models(&bin, &scratch, &out_path) else { continue };
        match base.as_mut() {
            None => base = Some(models),
            Some(base) => backfill(base, &models),
        }
    }
    let _ = std::fs::remove_dir_all(&scratch);
    base
}

/// Give every entry of `base` the fields `other`'s Codex treats as required,
/// without touching anything `base` already says.
///
/// Required is read off the dump: a key present on *every* entry is one that
/// build always emits, and most likely one it will not parse without. Keys
/// only some entries carry are optional there and are left out — inventing
/// them would put values on entries that never had them. The value comes from
/// the same model in `other` when it has one, else from its first entry.
fn backfill(base: &mut [Value], other: &[Value]) {
    let Some(first) = other.first().and_then(Value::as_object) else { return };
    let required: Vec<&String> = first
        .keys()
        .filter(|k| other.iter().all(|e| e.get(k.as_str()).is_some()))
        .collect();
    for entry in base.iter_mut() {
        let twin = other.iter().find(|o| slug_of(o) == slug_of(entry)).and_then(Value::as_object);
        let Some(o) = entry.as_object_mut() else { continue };
        for key in &required {
            if !o.contains_key(key.as_str()) {
                let value = twin.and_then(|t| t.get(key.as_str())).unwrap_or(&first[key.as_str()]);
                o.insert((*key).clone(), value.clone());
            }
        }
    }
}

fn dump_models(bin: &Path, scratch: &Path, out_path: &Path) -> Option<Vec<Value>> {
    // Straight to a file, never a pipe: the catalog carries the full harness
    // prompt for every model (hundreds of KiB), which would deadlock against an
    // undrained pipe buffer.
    let out_file = std::fs::File::create(out_path).ok()?;
    let mut child = codex_command(bin)
        .args(["debug", "models", "--bundled"])
        .env("CODEX_HOME", scratch)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| tracing::warn!("running {}: {e}", bin.display()))
        .ok()?;

    let deadline = Instant::now() + DUMP_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                tracing::warn!("{} debug models timed out", bin.display());
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                tracing::warn!("waiting on {}: {e}", bin.display());
                return None;
            }
        }
    };
    if !status.success() {
        tracing::warn!("{} debug models exited with {status}", bin.display());
        return None;
    }
    let raw = std::fs::read_to_string(out_path).ok()?;
    parse_models(&raw)
}

/// Accept both the documented `{"models": [...]}` envelope and a bare array,
/// so a future dump format change degrades to "no catalog" only if it is
/// genuinely unrecognizable.
fn parse_models(raw: &str) -> Option<Vec<Value>> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let models = match v {
        Value::Object(mut o) => o.remove("models")?,
        arr @ Value::Array(_) => arr,
        _ => return None,
    };
    match models {
        Value::Array(a) if !a.is_empty() => Some(a),
        _ => None,
    }
}

// ── entry synthesis ────────────────────────────────────────────────────────

fn slug_of(entry: &Value) -> &str {
    entry.get("slug").and_then(Value::as_str).unwrap_or_default()
}

/// The slug each selected model is published under, in picker order.
///
/// Preference order per model — see the module docs for why: its own slug when
/// the market id is one Codex already knows, then an unclaimed carrier, then
/// the market id as a slug of its own. Every result is distinct: carriers that
/// a model will claim as *itself* are held back, so the two can never collide,
/// and the market ids are unique to begin with.
fn assign(native: &[Value], models: &[String]) -> Vec<(String, String)> {
    let is_native = |slug: &str| native.iter().any(|m| slug_of(m) == slug);
    let mut carriers = pick_carriers(native)
        .into_iter()
        .filter(|slug| !models.iter().any(|m| m == slug))
        .collect::<Vec<_>>()
        .into_iter();
    models
        .iter()
        .map(|model| {
            let slug = if is_native(model) {
                model.clone()
            } else {
                carriers.next().unwrap_or_else(|| model.clone())
            };
            (slug, model.clone())
        })
        .collect()
}

/// The entry a synthesized one is cloned from: the best carrier if there is
/// one, so the clone inherits a shape the app is known to render, and any entry
/// at all otherwise — a catalog we could not recognize still beats none.
fn template(native: &[Value]) -> Option<&Value> {
    let best = pick_carriers(native).into_iter().next();
    best.and_then(|slug| native.iter().find(|m| slug_of(m) == slug)).or_else(|| native.first())
}

/// The native entries a market model may be published under *someone else's*
/// name, best first. An entry publishing itself goes through [`assign`] and is
/// held to none of this — nothing is being disguised there.
///
/// Everything here is read off the dump rather than named, so a new OpenAI
/// generation changes which slugs get used without changing this code:
///   - only entries the picker already lists qualify — a slug OpenAI hides is
///     a slug their allowlist need not carry either;
///   - `use_responses_lite` entries are skipped. Their slimmed-down request
///     shape is tied to one OpenAI model generation, and it is that same
///     current-generation set the desktop app labels from its own compiled-in
///     "power slider" table — a label our `display_name` cannot override.
fn pick_carriers(models: &[Value]) -> Vec<String> {
    let mut usable: Vec<&Value> = models
        .iter()
        .filter(|m| {
            m.get("visibility").and_then(Value::as_str) == Some("list")
                && m.get("use_responses_lite").and_then(Value::as_bool) != Some(true)
                && !slug_of(m).is_empty()
        })
        .collect();
    usable.sort_by_key(|m| m.get("priority").and_then(Value::as_i64).unwrap_or(i64::MAX));
    usable.into_iter().map(|m| slug_of(m).to_string()).collect()
}

/// A native entry, kept for internal lookups but out of the picker.
fn hidden(mut entry: Value) -> Value {
    if let Some(o) = entry.as_object_mut() {
        o.insert("visibility".into(), json!("hide"));
    }
    entry
}

/// An entry wearing a market model's identity. Its `slug` is left exactly as
/// the caller set it — a native one it keeps, or the market id a synthesized
/// entry was cloned under (see the module docs).
fn carrier(mut entry: Value, model: &str, order: usize) -> Value {
    let Some(o) = entry.as_object_mut() else { return entry };
    set(o, "display_name", json!(model));
    set(o, "description", json!("Bought through the Asale market."));
    set(o, "visibility", json!("list"));
    set(o, "supported_in_api", json!(true));
    // Ahead of every hidden native entry, in the order the buy page lists them.
    set(o, "priority", json!(order as i64 + 1));
    // Upgrade banners and first-run nudges belong to the model we replaced.
    set(o, "upgrade", Value::Null);
    set(o, "availability_nux", Value::Null);
    entry
}

fn set(o: &mut Map<String, Value>, key: &str, value: Value) {
    o.insert(key.to_string(), value);
}

fn write_atomic(path: &Path, body: &str) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("catalog");
    let tmp = dir.join(format!("{name}.asale-tmp-{}", std::process::id()));
    std::fs::write(&tmp, body).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("rename into {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native() -> Vec<Value> {
        vec![
            json!({"slug": "gpt-5.6-sol", "visibility": "list", "priority": 1,
                   "use_responses_lite": true, "base_instructions": "sol prompt"}),
            json!({"slug": "gpt-5.2", "visibility": "list", "priority": 29,
                   "use_responses_lite": false, "base_instructions": "5.2 prompt",
                   "upgrade": {"copy": "try sol"}}),
            json!({"slug": "gpt-5.5", "visibility": "list", "priority": 7,
                   "use_responses_lite": false, "base_instructions": "5.5 prompt"}),
            json!({"slug": "codex-auto-review", "visibility": "hide", "priority": 43}),
        ]
    }

    #[test]
    fn discovers_relocated_desktop_cli_before_legacy_binary() {
        let root = std::env::temp_dir().join(format!("asale-codex-paths-{}", std::process::id()));
        let current = root.join("ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex");
        let legacy = root.join("ChatGPT.app/Contents/Resources/codex");
        std::fs::create_dir_all(current.parent().unwrap()).unwrap();
        std::fs::write(&current, "").unwrap();
        std::fs::write(&legacy, "").unwrap();
        assert_eq!(bundled_binaries(&root), vec![current, legacy]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn carriers_are_listed_non_lite_natives_in_priority_order() {
        // sol has the better priority but a request shape tied to its own
        // generation; the hidden entry is not something the allowlist carries.
        assert_eq!(pick_carriers(&native()), ["gpt-5.5", "gpt-5.2"]);
        assert!(pick_carriers(&[]).is_empty());
    }

    #[test]
    fn a_carrier_keeps_its_slug_but_takes_our_identity() {
        let e = carrier(native()[1].clone(), "claude-fable-5", 0);
        assert_eq!(e["slug"], "gpt-5.2", "the slug is what gets past the app's allowlist");
        assert_eq!(e["display_name"], "claude-fable-5");
        assert_eq!(e["visibility"], "list");
        assert_eq!(e["priority"], 1, "listed ahead of the hidden natives");
        assert_eq!(e["base_instructions"], "5.2 prompt", "harness prompt is inherited");
        assert_eq!(e["upgrade"], Value::Null, "the replaced model's upgrade banner is not");
    }

    fn ids(models: &[&str]) -> Vec<String> {
        models.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_selection_longer_than_the_carriers_still_gets_published_in_full() {
        // The two carriers go first — they are browsable whatever the app's
        // allowlist says — and the rest take slugs of their own rather than
        // being dropped, which is what left the picker showing a prefix.
        assert_eq!(
            assign(&native(), &ids(&["claude-opus-5", "claude-sonnet-5", "claude-haiku-5"])),
            [
                ("gpt-5.5".into(), "claude-opus-5".to_string()),
                ("gpt-5.2".into(), "claude-sonnet-5".to_string()),
                ("claude-haiku-5".into(), "claude-haiku-5".to_string()),
            ]
        );
    }

    #[test]
    fn a_model_codex_already_knows_is_published_as_itself() {
        // sol is no carrier — but publishing it under its own slug disguises
        // nothing, and it leaves gpt-5.5 free for the model that needs one.
        assert_eq!(
            assign(&native(), &ids(&["gpt-5.6-sol", "claude-opus-5"])),
            [
                ("gpt-5.6-sol".into(), "gpt-5.6-sol".to_string()),
                ("gpt-5.5".into(), "claude-opus-5".to_string()),
            ]
        );
        // And a carrier a later model will claim as itself is never handed to
        // an earlier one, which would leave both wanting the same slug.
        assert_eq!(
            assign(&native(), &ids(&["claude-opus-5", "gpt-5.5"])),
            [
                ("gpt-5.2".into(), "claude-opus-5".to_string()),
                ("gpt-5.5".into(), "gpt-5.5".to_string()),
            ]
        );
    }

    #[test]
    fn a_synthesized_entry_is_cloned_from_the_best_carrier() {
        assert_eq!(slug_of(template(&native()).unwrap()), "gpt-5.5");
        assert!(template(&[]).is_none(), "nothing to clone from an empty catalog");
    }

    #[test]
    fn parse_models_accepts_both_envelopes() {
        assert_eq!(parse_models(r#"{"models":[{"slug":"a"}]}"#).unwrap().len(), 1);
        assert_eq!(parse_models(r#"[{"slug":"a"}]"#).unwrap().len(), 1);
        assert!(parse_models(r#"{"models":[]}"#).is_none(), "an empty catalog is not usable");
        assert!(parse_models("not json").is_none());
    }

    #[test]
    fn backfill_adds_only_the_fields_another_codex_requires() {
        // The desktop app's newer dump (base) dropped a field the older npm
        // Codex still requires; that Codex then refused to start at all.
        let mut base = vec![
            json!({"slug": "gpt-5.5", "visibility": "list", "default_service_tier": "flex"}),
            json!({"slug": "gpt-6", "visibility": "list"}),
        ];
        let older = vec![
            json!({"slug": "gpt-5.5", "visibility": "hide", "supports_parallel_tool_calls": false,
                   "legacy_only_sometimes": 1}),
            json!({"slug": "gpt-5.2", "visibility": "list", "supports_parallel_tool_calls": true}),
        ];
        backfill(&mut base, &older);
        assert_eq!(base[0]["supports_parallel_tool_calls"], false, "the same model's value wins");
        assert_eq!(base[1]["supports_parallel_tool_calls"], false, "else the first entry's");
        assert_eq!(base[0]["visibility"], "list", "nothing base says is overwritten");
        assert_eq!(base[0]["default_service_tier"], "flex");
        assert!(base[0].get("legacy_only_sometimes").is_none(), "optional keys are not invented");
        backfill(&mut base, &[]);
        assert_eq!(base.len(), 2, "an empty dump changes nothing");
    }

    #[test]
    fn finds_nvm_installs_that_the_gui_path_cannot_see() {
        let root = std::env::temp_dir().join(format!("asale-codex-nvm-{}", std::process::id()));
        let bin = root.join(".nvm/versions/node/v22.0.0/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("codex"), "").unwrap();
        let found = dedup_installs(well_known_dirs(&root).into_iter().map(|d| d.join("codex")).collect());
        assert!(found.contains(&bin.join("codex")), "{found:?}");
        // The same install reached twice (PATH and the nvm scan) counts once.
        let twice = dedup_installs(vec![bin.join("codex"), bin.join("codex"), root.join("missing/codex")]);
        assert_eq!(twice, vec![bin.join("codex")]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_command_puts_the_binarys_own_dir_first_on_path() {
        let cmd = codex_command(Path::new("/opt/node/bin/codex"));
        let path = cmd.get_envs().find(|(k, _)| *k == "PATH").and_then(|(_, v)| v).unwrap();
        assert!(path.to_string_lossy().starts_with("/opt/node/bin"), "{path:?}");
    }

    #[test]
    fn is_ours_only_matches_the_file_we_generate() {
        // Both sides of the first assertion read `$HOME`, which is
        // process-global: without the lock a test that repoints it in between
        // makes this compare two different homes and fail for a reason that has
        // nothing to do with `is_ours`.
        let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(is_ours(&path().to_string_lossy()));
        assert!(!is_ours("/Users/someone/.codex/my-own-catalog.json"));
    }
}

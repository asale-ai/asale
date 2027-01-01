//! The Claude Code fingerprint, loaded at run time.
//!
//! A Claude *subscription* request has to look like it came from Claude Code:
//! the billing block in `system`, the `metadata.user_id` shape, the beta list
//! and the SDK's header identity. None of that lives in this repository. It is
//! a closed-source WebAssembly module, signed with an Ed25519 key whose public
//! half is pinned into release builds (`ASALE_CLOAK_PUBKEY`), and run here
//! through [`asale_cloak_host`] — an interpreter with no imports, so the module
//! can see nothing but the request it is handed.
//!
//! Where a module comes from, best first:
//!
//! 1. `ASALE_CLOAK_DIR` — a directory holding `manifest.json` + `cloak.wasm`
//!    (development: point it at `asale-cloak/dist/<version>`);
//! 2. the cache under the daemon data directory, refreshed while selling.
//!
//! Both are verified the same way, and the highest version wins. A
//! version lower than the highest this install has ever verified is refused,
//! so an old signed module cannot be replayed to roll a fix back.
//!
//! With no module, Claude *subscription* lanes are not served (the publisher
//! does not declare them; a task that arrives anyway is refused without
//! touching the account). API-key Claude lanes are unaffected: they only ever
//! got the body patch, and go out as the caller sent them.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use asale_cloak_host::{Cloak, CloakRequest, MANIFEST_NAME, WASM_NAME};
pub use asale_cloak_host::{CloakResult, Op};

/// Build-time / run-time name of the pinned public key.
pub const PUBKEY_ENV: &str = "ASALE_CLOAK_PUBKEY";
/// Where published modules live; `cloak/latest.json` under it.
const DEFAULT_BASE: &str = "https://asale-cdn.oss-ap-northeast-1.aliyuncs.com/client";
/// How often the CDN is asked for a newer module.
const REFRESH_EVERY: Duration = Duration::from_secs(6 * 3600);
/// After a failed check, try again sooner.
const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);
/// A module is a few hundred KB; anything near this is not one.
const MAX_WASM: usize = 16 << 20;

static CURRENT: RwLock<Option<Arc<Cloak>>> = RwLock::new(None);
static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// The pinned verifying key, build time first, then the environment.
pub fn pinned_pubkey() -> Option<String> {
    option_env!("ASALE_CLOAK_PUBKEY")
        .map(str::to_string)
        .or_else(|| std::env::var(PUBKEY_ENV).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn key() -> Result<ed25519_dalek::VerifyingKey, String> {
    let b64 = pinned_pubkey().ok_or_else(|| format!("no {PUBKEY_ENV} pinned in this build"))?;
    asale_cloak_host::parse_pubkey(&b64)
}

fn cache_dir() -> Option<PathBuf> {
    DATA_DIR.get().map(|d| d.join("cloak"))
}

/// Whether a verified module is loaded.
pub fn available() -> bool {
    current().is_some() || ASSUME_AVAILABLE.load(std::sync::atomic::Ordering::Relaxed)
}

static ASSUME_AVAILABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// For other crates' tests that build Claude declarations without a module:
/// makes [`available`] report true. Never called outside tests.
#[doc(hidden)]
pub fn assume_available_for_tests() {
    ASSUME_AVAILABLE.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The loaded module's version, if any.
pub fn version() -> Option<u64> {
    current().map(|c| c.version())
}

fn current() -> Option<Arc<Cloak>> {
    CURRENT.read().ok().and_then(|g| g.clone())
}

/// The highest version this install has ever verified (anti-rollback floor).
fn highest_seen() -> u64 {
    cache_dir()
        .and_then(|d| std::fs::read_to_string(d.join("highest")).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn note_seen(v: u64) {
    if v <= highest_seen() {
        return;
    }
    if let Some(d) = cache_dir() {
        let _ = std::fs::create_dir_all(&d);
        let _ = write_atomic(&d.join("highest"), v.to_string().as_bytes());
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Install `c` if it is newer than what is loaded and not below the floor.
fn offer(c: Cloak, source: &str) -> bool {
    let v = c.version();
    if v < highest_seen() {
        tracing::warn!(version = v, floor = highest_seen(), source, "cloak: refusing a module older than one already verified");
        return false;
    }
    let Ok(mut slot) = CURRENT.write() else { return false };
    if slot.as_ref().is_some_and(|cur| cur.version() >= v) {
        return false;
    }
    *slot = Some(Arc::new(c));
    drop(slot);
    note_seen(v);
    tracing::info!(version = v, source, "cloak: module loaded");
    true
}

fn load_dir(dir: &Path, key: &ed25519_dalek::VerifyingKey) -> Result<Cloak, String> {
    let manifest = std::fs::read(dir.join(MANIFEST_NAME)).map_err(|e| format!("{}: {e}", dir.display()))?;
    let wasm = std::fs::read(dir.join(WASM_NAME)).map_err(|e| format!("{}: {e}", dir.display()))?;
    Cloak::load(&manifest, &wasm, key)
}

/// Load the best local module. Call once at start-up with the daemon's data
/// directory; safe to call again (a lower version never replaces a higher).
pub fn init(data_dir: &Path) {
    if prohibited() { return; }
    let _ = DATA_DIR.set(data_dir.to_path_buf());
    let key = match key() {
        Ok(k) => k,
        Err(e) => {
            tracing::warn!("cloak: {e}; Claude subscription lanes will not be served");
            return;
        }
    };
    let mut candidates: Vec<(String, Result<Cloak, String>)> = Vec::new();
    if let Ok(dir) = std::env::var("ASALE_CLOAK_DIR") {
        if !dir.trim().is_empty() {
            candidates.push(("ASALE_CLOAK_DIR".into(), load_dir(Path::new(dir.trim()), &key)));
        }
    }
    if let Some(d) = cache_dir() {
        if d.join(MANIFEST_NAME).exists() {
            candidates.push(("cache".into(), load_dir(&d, &key)));
        }
    }
    for (source, c) in candidates {
        match c {
            Ok(c) => {
                offer(c, &source);
            }
            Err(e) => tracing::warn!(source, "cloak: {e}"),
        }
    }
}

fn base_url() -> String {
    std::env::var("ASALE_DL_BASE")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_BASE.to_string())
}

/// Ask the CDN for a newer module; on success it is cached and swapped in.
/// Returns the version now loaded.
async fn refresh() -> Result<Option<u64>, String> {
    let key = key()?;
    let base = base_url();
    let http = crate::http::upstream();
    let get = |url: String| {
        let http = http.clone();
        async move {
            let resp = http
                .get(&url)
                .timeout(Duration::from_secs(60))
                .send()
                .await
                .map_err(|e| format!("{url}: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!("{url}: HTTP {}", resp.status()));
            }
            let bytes = resp.bytes().await.map_err(|e| format!("{url}: {e}"))?;
            if bytes.len() > MAX_WASM {
                return Err(format!("{url}: {} bytes is too large", bytes.len()));
            }
            Ok::<_, String>(bytes.to_vec())
        }
    };
    let envelope = get(format!("{base}/cloak/latest.json")).await?;
    let manifest = asale_cloak_host::verify_manifest(&envelope, &key)?;
    if version().is_some_and(|v| v >= manifest.version) || manifest.version < highest_seen() {
        return Ok(version());
    }
    let wasm = get(format!("{base}/cloak/{}/{}", manifest.version, WASM_NAME)).await?;
    let cloak = tokio::task::spawn_blocking(move || Cloak::load(&envelope, &wasm, &key).map(|c| (c, envelope, wasm)))
        .await
        .map_err(|e| e.to_string())?;
    let (cloak, envelope, wasm) = cloak?;
    if let Some(d) = cache_dir() {
        // wasm first: a manifest without its module is just a failed load.
        let saved = std::fs::create_dir_all(&d)
            .and_then(|_| write_atomic(&d.join(WASM_NAME), &wasm))
            .and_then(|_| write_atomic(&d.join(MANIFEST_NAME), &envelope));
        if let Err(e) = saved {
            tracing::warn!("cloak: could not cache module: {e}");
        }
    }
    offer(cloak, "cdn");
    Ok(version())
}

/// Cancel and join the worker before clearing CURRENT so a late network
/// response cannot reactivate a module after the last account stopped selling.
#[derive(Default)]
pub struct SellerModule {
    worker: Option<tokio::task::JoinHandle<()>>,
}

pub fn prohibited() -> bool {
    matches!(std::env::var("ASALE_CLOAK").unwrap_or_default().trim().to_ascii_lowercase().as_str(), "off" | "0" | "false")
}

pub fn status() -> serde_json::Value {
    let module = current();
    serde_json::json!({
        "disabled": prohibited(), "loaded": module.is_some(),
        "version": module.as_ref().map(|c| c.version()),
        "sha256": module.as_ref().map(|c| c.sha256()),
        "verified": module.is_some(),
    })
}

impl SellerModule {
    pub async fn reconcile(&mut self, selling: bool, data_dir: &Path) {
        if !selling || prohibited() {
            if let Some(worker) = self.worker.take() {
                worker.abort();
                let _ = worker.await;
                clear_download(data_dir);
            }
            if let Ok(mut slot) = CURRENT.write() { *slot = None; }
            return;
        }
        if self.worker.as_ref().is_some_and(|w| !w.is_finished()) || pinned_pubkey().is_none() {
            return;
        }
        init(data_dir);
        self.worker = Some(tokio::spawn(async {
            loop {
                let wait = match refresh().await {
                    Ok(_) => REFRESH_EVERY,
                    Err(e) => {
                        tracing::warn!("cloak: refresh failed: {e}");
                        if available() { REFRESH_EVERY } else { RETRY_AFTER }
                    }
                };
                tokio::time::sleep(wait).await;
            }
        }));
    }
}

/// Only remove our two downloaded files. The rollback floor and installation
/// identity must survive, as must any external developer-selected module.
pub fn clear_download(data_dir: &Path) {
    let cache = data_dir.join("cloak");
    if std::fs::symlink_metadata(&cache).is_ok_and(|m| m.is_dir()) {
        for name in [MANIFEST_NAME, WASM_NAME] {
            if let Err(e) = std::fs::remove_file(cache.join(name)) {
                if e.kind() != std::io::ErrorKind::NotFound { tracing::warn!("cloak: cache cleanup failed: {e}"); }
            }
        }
    }
}

impl Drop for SellerModule {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() { worker.abort(); }
    }
}

// A queued blocking call must not start after the last seller disconnected.
// Keep the read guard until the interpreter returns so stop waits for in-flight calls.
fn while_loaded<T>(expected: &Arc<Cloak>, call: impl FnOnce(&Cloak) -> Result<T, String>) -> Result<T, String> {
    let slot = CURRENT.read().map_err(|_| "module state unavailable")?;
    let live = slot.as_ref().filter(|c| Arc::ptr_eq(c, expected)).ok_or("module no longer active")?;
    call(live)
}

/// Per-install secret the module derives a stable device id from. Persisted
/// next to the cached module so the id survives restarts, as Claude Code's
/// does; process-random if there is nowhere to keep it.
fn install_seed() -> String {
    static SEED: OnceLock<String> = OnceLock::new();
    SEED.get_or_init(|| {
        let path = cache_dir().map(|d| d.join("install_seed"));
        if let Some(s) = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) {
            let s = s.trim().to_string();
            if s.len() >= 32 {
                return s;
            }
        }
        let fresh = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        if let Some(p) = path {
            let _ = p.parent().map(std::fs::create_dir_all);
            let _ = write_atomic(&p, fresh.as_bytes());
        }
        fresh
    })
    .clone()
}

/// Dress one Claude request. `oauth` is whether the bearer is a subscription
/// token; the module always returns the header identity, and the caller
/// applies it only when this is true.
///
/// Runs the interpreter on a blocking thread: a large agentic body costs a
/// noticeable fraction of a second.
pub async fn dress(op: Op, body: Vec<u8>, session_id: &str, oauth: bool) -> Result<CloakResult, String> {
    #[cfg(test)]
    if current().is_none() && TEST_STUB.with(|s| s.get()) {
        // The executor's own tests are about the relay, not the fingerprint
        // (that is `pnpm test:cloak`): stand in with a pass-through.
        let _ = (op, body, session_id, oauth);
        return Ok(CloakResult { body: None, headers: Vec::new(), drop_headers: Vec::new(), cloaked: false, tool_names: Vec::new() });
    }
    let cloak = current().ok_or("no Claude Code fingerprint module is loaded")?;
    let req = CloakRequest {
        op,
        body,
        session_id: session_id.to_string(),
        oauth,
        now_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        install_seed: install_seed(),
        nonce: uuid::Uuid::new_v4().into_bytes(),
        claude_code_version: crate::executor::claude_code_version(),
    };
    tokio::task::spawn_blocking(move || while_loaded(&cloak, |c| c.call(&req))).await.map_err(|e| e.to_string())?
}

/// One slice of the program returned to a certification challenge.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CertPick {
    pub index: u64,
    /// Lowercase hex SHA-256 of the bytes sent for this slice.
    pub sha256: String,
}

/// What the module is asked to answer and seal.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CertQuestion {
    pub challenge_id: i64,
    pub nonce: String,
    /// Lowercase hex SHA-256 of every chunk of the running program, in order.
    pub chunk_hashes: Vec<String>,
    pub picks: Vec<CertPick>,
    pub pid: u32,
    /// Process start, Unix ms.
    pub started_at: i64,
    pub session_id: String,
}

/// The module's answer: the whole-program digest and, from a build that
/// carries the seal key, the seal over the whole answer.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct CertAnswer {
    pub whole: String,
    #[serde(default)]
    pub seal: Option<String>,
}

/// Answer a certification challenge through the module. `None` when no module
/// is loaded — the caller then sends no process proof at all, which the server
/// grades as unbound. The digest formula and the seal key live only in the
/// signed module, so this repository carries neither.
pub async fn certify(q: CertQuestion) -> Option<Result<CertAnswer, String>> {
    #[cfg(test)]
    if current().is_none() && TEST_STUB.with(|s| s.get()) {
        return Some(Ok(CertAnswer { whole: format!("stub:{}", q.chunk_hashes.len()), seal: None }));
    }
    let cloak = current()?;
    let input = match serde_json::to_vec(&serde_json::json!({ "op": "cert_answer", "cert": q })) {
        Ok(v) => v,
        Err(e) => return Some(Err(e.to_string())),
    };
    let raw = match tokio::task::spawn_blocking(move || while_loaded(&cloak, |c| c.call_raw(&input))).await {
        Ok(r) => r,
        Err(e) => return Some(Err(e.to_string())),
    };
    Some(raw.and_then(|raw| {
        #[derive(serde::Deserialize)]
        struct Out {
            #[serde(default)]
            cert: Option<CertAnswer>,
            #[serde(default)]
            error: Option<String>,
        }
        let out: Out = serde_json::from_slice(&raw).map_err(|e| format!("module output: {e}"))?;
        if let Some(e) = out.error {
            return Err(format!("module: {e}"));
        }
        // A module older than `cert_answer` answers some other shape.
        out.cert.ok_or_else(|| "module does not answer certification challenges".to_string())
    }))
}

// Keep the inputs to certification explicit. Newly added account/profile
// properties must never cross this boundary by accident.
fn allowed_evidence(mut account: serde_json::Value) -> serde_json::Value {
    let Some(fields) = account.as_object_mut() else { return serde_json::Value::Null; };
    fields.retain(|name, value| match name.as_str() {
        "account_id" | "fingerprint" | "plan_header" | "plan" | "live_tier" |
        "live_organization" | "live_email" => value.is_string() || value.is_null(),
        "paidTier" | "currentTier" => {
            let Some(tier) = value.as_object_mut() else { return false; };
            tier.retain(|field,v| matches!(field.as_str(),"id"|"name") && (v.is_string() || v.is_null()));
            true
        }
        _ => false,
    });
    account
}

/// Carry the signed module's subscription evidence through the host ABI.
pub async fn certify_subscription(question: serde_json::Value) -> Option<serde_json::Value> {
    let cloak = current()?;
    let accounts:Vec<_> = question["accounts"].as_array()?.iter().cloned().map(allowed_evidence).collect();
    let subscription = serde_json::json!({
        "challenge_id": question["challenge_id"].as_i64()?, "nonce": question["nonce"].as_str()?,
        "session_id": question["session_id"].as_str()?, "provider": question["provider"].as_str()?,
        "model": question["model"].as_str()?, "accounts": accounts,
    });
    let input = serde_json::to_vec(&serde_json::json!({ "op": "cert_subscription", "subscription": subscription })).ok()?;
    let response = tokio::task::spawn_blocking(move || while_loaded(&cloak, |c| c.call_raw(&input))).await.ok()?.ok()?;
    serde_json::from_slice::<serde_json::Value>(&response).ok()?.get_mut("subscription").map(serde_json::Value::take)
}

#[cfg(test)]
thread_local! {
    /// Tests run with a pass-through stub unless they switch it off to see the
    /// no-module path. Per thread: `#[tokio::test]` runs on the test's thread.
    pub(crate) static TEST_STUB: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Whether `name` is one the module said the caller must not forward.
pub fn is_dropped(res: &CloakResult, name: &str) -> bool {
    res.drop_headers.iter().any(|d| d.eq_ignore_ascii_case(name))
}

#[test]
fn certification_allows_only_documented_fields() {
    use serde_json::json;
    let data = json!({"account_id":"seller","plan":"plus","refresh_token":"private","api_key":"private",
        "currentTier":{"id":"paid","access_token":"private"},"live_email":{"arbitrary":"private"}});
    assert_eq!(allowed_evidence(data), json!({"account_id":"seller","plan":"plus","currentTier":{"id":"paid"}}));
}

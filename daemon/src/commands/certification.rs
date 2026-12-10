//! Seller certification: reading where this device stands, collecting the
//! environment report an application carries, and filing or withdrawing one.
//!
//! Certification is the middle market segment — a subscription seller whose
//! device passed the platform's review and keeps passing its spot checks. The
//! review is of the *machine*, so an application carries a description of it.
//! That description is the sensitive part of this module, and three rules keep
//! it honest:
//!
//!   * **The report has exactly the keys the server publishes** as `collects`
//!     ([`REPORT_KEYS`]). The UI lists those eight to the user before asking
//!     for consent, so a ninth key here would be collected behind their back.
//!     No host name, no user name, no home directory, no environment variable
//!     other than the proxy ones named in [`PROXY_VARS`].
//!   * **Nothing in it is a secret.** A proxy URL is reduced to `host:port`
//!     ([`redact_proxy`]) and an upstream to `scheme://host` ([`origin_of`]);
//!     both drop credentials rather than mask them.
//!   * **Collecting is not sending.** [`certification_env_report`] only returns
//!     the report so the UI can show it verbatim. [`certification_apply`] sends
//!     what the user was shown, and only when the caller passes an explicit
//!     `consent: true` — the daemon never files one on its own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use super::server_client::{authed, urlencoding_simple};
use super::{err, R};
use crate::cmd_err;
use crate::state::AppState;

/// The keys of an environment report — the server's published `collects` list.
/// The server drops anything else; this module never produces anything else.
pub const REPORT_KEYS: [&str; 8] = [
    "os",
    "os_version",
    "arch",
    "client_version",
    "build_channel",
    "executable_sha256",
    "proxy_env",
    "provider_base_urls",
];

/// The proxy environment variables a report may mention. Nothing outside this
/// list is ever read for it.
const PROXY_VARS: [&str; 9] = [
    asale_client_core::http::PROXY_ENV,
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// How many `NO_PROXY` entries a report carries. The list is the operator's
/// own and can be long; the server refuses a report over 16 KB.
const NO_PROXY_MAX: usize = 32;

// ---------------------------------------------------------------------------
// Build identity
// ---------------------------------------------------------------------------

/// What a build can say about itself beyond the plain report.
///
/// **This is where runtime build verification goes when it exists.** Today
/// there is none: the client can describe its environment but cannot *prove*
/// it, and a modified client can report whatever it likes. The nearest thing
/// is the executable challenge answered in [`certification_apply`], which
/// shows the machine holds the official program's bytes — not that they run. So the report is
/// the client's own account of the machine, and the application is decided by
/// a person plus the platform's ongoing spot checks of what the lane actually
/// serves — not by anything in here.
///
/// Nothing here fabricates a proof. [`ThisBuild::attest`] returns `None`, and
/// `build_channel` is a label fixed at build time (see [`channel_of`]), not
/// evidence of which binary is running.
pub trait BuildAttestation: Send + Sync {
    /// The `build_channel` this binary reports.
    fn channel(&self) -> &'static str;
    /// A signed proof over `report`, or `None` when this build cannot make one
    /// — which today is every build.
    ///
    /// The certification contract has no field for a proof yet, so even a
    /// `Some` is only handed to the UI (see [`certification_env_report`]) and
    /// is **not** added to the report or to the request — an implementation
    /// that needs it sent extends [`certification_apply`] together with the
    /// server contract, not the report's key set.
    fn attest(&self, report: &Value) -> Option<Value>;
}

/// The `build_channel` for a label baked in at compile time.
///
/// The packaging scripts set `ASALE_BUILD_CHANNEL=release`; a binary built any
/// other way has no label and reports `dev`. It is self-reported either way —
/// useful to a reviewer for telling a packaged release from a local build, and
/// nothing more.
fn channel_of(label: Option<&'static str>) -> &'static str {
    match label.map(str::trim) {
        Some(l) if !l.is_empty() => l,
        _ => "dev",
    }
}

/// This binary: describes itself, proves nothing.
pub struct ThisBuild;

impl BuildAttestation for ThisBuild {
    fn channel(&self) -> &'static str {
        channel_of(option_env!("ASALE_BUILD_CHANNEL"))
    }
    fn attest(&self, _report: &Value) -> Option<Value> {
        None
    }
}

/// The attestation implementation compiled into this binary.
pub fn build() -> &'static dyn BuildAttestation {
    &ThisBuild
}

/// SHA-256 of the running executable, lowercase hex; empty when the file could
/// not be read (reported as-is rather than guessed).
///
/// Of *this process's* executable: in the desktop app the daemon runs inside
/// the shell, so this is the shell binary's hash, not a standalone `asaled`'s.
/// Hashed once — the file does not change under a running process in any way
/// that matters here, and it is tens of megabytes.
async fn executable_sha256() -> String {
    static HASH: OnceLock<String> = OnceLock::new();
    if let Some(h) = HASH.get() {
        return h.clone();
    }
    let hash = tokio::task::spawn_blocking(|| {
        use sha2::{Digest, Sha256};
        let path = std::env::current_exe().ok()?;
        let mut file = std::fs::File::open(path).ok()?;
        let mut hasher = Sha256::new();
        std::io::copy(&mut file, &mut hasher).ok()?;
        Some(format!("{:x}", hasher.finalize()))
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default();
    HASH.get_or_init(|| hash).clone()
}

/// Which build this is: `{version, build_channel, executable_sha256}`.
///
/// The Settings page shows it so a user can compare the hash with a published
/// release, and it is the same three values an environment report carries.
pub async fn build_identity() -> R<Value> {
    Ok(json!({
        "version": asale_client_core::http::VERSION,
        "build_channel": build().channel(),
        "executable_sha256": executable_sha256().await,
    }))
}

// ---------------------------------------------------------------------------
// Redaction — pure, so it can be tested without an environment
// ---------------------------------------------------------------------------

/// Characters a host, a port and an IPv6 literal are made of. Anything else in
/// a candidate `host:port` means the split went wrong, and the value is dropped.
fn is_host_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']')
}

/// The authority of a URL with its credentials removed: `host[:port]`.
///
/// Takes what follows the **last** `@` of the whole string before cutting the
/// path. The order is deliberate: a password may contain an unescaped `/`
/// (`http://u:pa/ss@host:1`), and cutting the path first would leave `u:pa` —
/// half a password — as the "host". Reading from the last `@` can at worst
/// misread a URL whose *path* contains one, and then it reports a wrong host,
/// never a credential.
fn host_port(rest: &str) -> Option<String> {
    let after_user = rest.rsplit('@').next().unwrap_or(rest);
    let authority = after_user.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.trim().to_ascii_lowercase();
    (!authority.is_empty() && authority.chars().all(is_host_char)).then_some(authority)
}

/// A proxy setting reduced to `host:port` — no scheme, no user name, no
/// password, no path. Empty when the value cannot be read as a host, which the
/// report shows as "set, but not something we could describe".
pub fn redact_proxy(raw: &str) -> String {
    let raw = raw.trim();
    let rest = raw.split_once("://").map_or(raw, |(_, rest)| rest);
    host_port(rest).unwrap_or_default()
}

/// A `NO_PROXY` list with each entry reduced the same way. Its entries are
/// hosts and suffixes rather than URLs, but nothing stops one being written as
/// a URL, so they go through the same reduction.
pub fn redact_no_proxy(raw: &str) -> String {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| match entry {
            // The one entry that is not a host: "bypass everything".
            "*" => Some("*".to_string()),
            _ => Some(redact_proxy(entry)).filter(|host| !host.is_empty()),
        })
        .take(NO_PROXY_MAX)
        .collect::<Vec<_>>()
        .join(",")
}

/// `scheme://host[:port]` of an upstream base URL — no credentials, no path, no
/// query. `None` for anything that is not an absolute URL.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme.is_empty() || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return None;
    }
    Some(format!("{scheme}://{}", host_port(rest)?))
}

/// The proxy variables set in `vars`, each reduced to what a report may carry.
/// Unset and empty ones are left out, so the keys alone say which are in use.
fn proxy_report<'a>(vars: impl Iterator<Item = (&'a str, String)>) -> Map<String, Value> {
    vars.filter(|(_, value)| !value.trim().is_empty())
        .map(|(name, value)| {
            let shown = match name.eq_ignore_ascii_case("NO_PROXY") {
                true => redact_no_proxy(&value),
                false => redact_proxy(&value),
            };
            (name.to_string(), json!(shown))
        })
        .collect()
}

/// `provider → [origin]` for the accounts connected on this machine.
///
/// `(provider, base)` pairs come in, where `base` is the URL that account's
/// traffic is actually sent to. Bases that are not URLs are dropped.
fn provider_origins(bases: impl Iterator<Item = (String, String)>) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (provider, base) in bases {
        if let Some(origin) = origin_of(&base) {
            out.entry(provider).or_default().insert(origin);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Collection
// ---------------------------------------------------------------------------

/// The operating system's version as it names itself — never a host name.
///
/// No crate for this is in the tree and one question is not worth adding one:
/// each platform has a file or a stock tool that answers it.
fn os_version() -> String {
    #[cfg(target_os = "macos")]
    {
        command_line("sw_vers", &["-productVersion"])
    }
    #[cfg(target_os = "linux")]
    {
        // `PRETTY_NAME` is the distribution; the kernel release sits beside it
        // because the same distribution ships several. Neither file holds the
        // host name (that is `/proc/sys/kernel/hostname`, which is not read).
        let distro = std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("PRETTY_NAME="))
                    .map(|v| v.trim().trim_matches('"').to_string())
            })
            .unwrap_or_default();
        let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        match (distro.is_empty(), kernel.is_empty()) {
            (false, false) => format!("{distro} (kernel {kernel})"),
            (false, true) => distro,
            (true, _) => kernel,
        }
    }
    #[cfg(target_os = "windows")]
    {
        // "Microsoft Windows [Version 10.0.22631.3447]"
        command_line("cmd", &["/c", "ver"])
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        String::new()
    }
}

/// First non-empty line a stock system tool prints, or empty if it could not
/// be run. Capped: this goes into a report with a size limit.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn command_line(program: &str, args: &[&str]) -> String {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(out) = cmd.output() else { return String::new() };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(120).collect())
        .unwrap_or_default()
}

/// The upstream every connected account's traffic goes to, as `(provider,
/// base)`. A vendor's is fixed at compile time; a custom endpoint's is the URL
/// the operator entered, read from the same setting the executor reads.
async fn connected_bases(state: &AppState) -> R<Vec<(String, String)>> {
    let tools = state.store.list_tools().await.map_err(err)?;
    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        let custom = state
            .store
            .get_setting(&crate::publisher::custom_base_key(&tool.account_id))
            .await
            .ok()
            .flatten()
            .filter(|base| !base.is_empty());
        let base = match custom {
            Some(base) if tool.provider == crate::publisher::CUSTOM_PROVIDER => base,
            _ => asale_protocol::spec_of(&tool.provider).map(|s| s.api_base.to_string()).unwrap_or_default(),
        };
        out.push((tool.provider, base));
    }
    Ok(out)
}

/// Collect this machine's environment report and return it — **without sending
/// it anywhere**.
///
/// `{report, attestation}`: `report` holds exactly [`REPORT_KEYS`], and is what
/// the UI shows the user verbatim before they consent. `attestation` is what
/// this build can prove about that report, which today is always `null` (see
/// [`BuildAttestation`]).
pub async fn certification_env_report(state: &AppState) -> R<Value> {
    let proxy_env = proxy_report(PROXY_VARS.iter().filter_map(|name| Some((*name, std::env::var(name).ok()?))));
    let provider_base_urls = provider_origins(connected_bases(state).await?.into_iter());
    let os_version = tokio::task::spawn_blocking(os_version).await.unwrap_or_default();
    let report = json!({
        "os": std::env::consts::OS,
        "os_version": os_version,
        "arch": std::env::consts::ARCH,
        "client_version": asale_client_core::http::VERSION,
        "build_channel": build().channel(),
        "executable_sha256": executable_sha256().await,
        "proxy_env": proxy_env,
        "provider_base_urls": provider_base_urls,
    });
    let attestation = build().attest(&report);
    Ok(json!({ "report": report, "attestation": attestation }))
}

/// `report` cut down to the published keys, or `None` if it is not an object
/// or nothing of it survives. The server does the same; doing it here means a
/// caller cannot use this daemon to send anything the user was not shown a
/// name for.
fn published_only(report: &Value) -> Option<Value> {
    let kept: Map<String, Value> = report
        .as_object()?
        .iter()
        .filter(|(key, _)| REPORT_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!kept.is_empty()).then_some(Value::Object(kept))
}

// ---------------------------------------------------------------------------
// Server calls
// ---------------------------------------------------------------------------

/// Where this account's devices stand: thresholds, the published `collects`
/// list, and one row per device with what it still lacks and any application.
///
/// Adds `this_device` to each row and `this_device_id` to the answer — an
/// application describes the machine it is filed from, so the UI needs to know
/// which row that is (and that there may be none, on a device the server has
/// not seen yet).
pub async fn certification_status(state: &AppState) -> R<Value> {
    let mut v = authed(state, reqwest::Method::GET, "/api/v1/certifications", None).await?;
    let own = state.device_id();
    if let Some(devices) = v["devices"].as_array_mut() {
        for d in devices {
            let is_self = d["device_id"].as_str() == Some(own.as_str());
            d["this_device"] = json!(is_self);
        }
    }
    v["this_device_id"] = json!(own);
    Ok(v)
}

/// File an application for **this device**, carrying `env_report`.
///
/// Refuses without `consent == true` before any request is made: the report
/// describes the user's machine and only they can agree to send it. The device
/// is always this one — the report was collected here, and filing it under
/// another device's id would describe the wrong machine.
pub async fn certification_apply(state: &AppState, env_report: Value, consent: bool) -> R<Value> {
    if !consent {
        return Err(cmd_err!(
            "errors.certification.consentRequired",
            "consent to collecting the environment report is required"
        ));
    }
    let Some(report) = published_only(&env_report) else {
        return Err(cmd_err!("errors.certification.badReport", "the environment report is missing or malformed"));
    };
    // An attestation would ride along here once the contract has a field for
    // it. Today the body is exactly these three.
    let body = json!({ "device_id": state.device_id(), "env_report": report, "consent": true });
    let mut v = authed(state, reqwest::Method::POST, "/api/v1/certifications", Some(body)).await?;
    // The server may follow up with an executable challenge (see
    // [`answer_challenge`]). It is answered here and now, without asking: it
    // reads only this program's own bytes, which the user already agreed to
    // have hashed. A failed answer leaves the application filed.
    if let Some(ch) = v.get("challenge").filter(|c| c.is_object()).cloned() {
        v["challenge_outcome"] = match answer_challenge(state, &ch).await {
            Ok(r) => r.get("outcome").cloned().unwrap_or(Value::Null),
            Err(e) => {
                tracing::warn!(error = %e, "certification challenge not answered");
                Value::Null
            }
        };
    }
    Ok(v)
}

/// The most slices a challenge may ask for, and the largest slice; anything
/// beyond is not a challenge this daemon answers.
const CHALLENGE_MAX_PICKS: usize = 16;
const CHALLENGE_MAX_CHUNK: u64 = 1024 * 1024;

/// Read the `chunk_size`-byte slices at `indices` of the file at `path`. The
/// last slice of a file may be shorter; an index past the end is an error.
fn read_chunks(path: &std::path::Path, chunk_size: u64, indices: &[u64]) -> std::io::Result<Vec<(u64, Vec<u8>)>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let mut out = Vec::with_capacity(indices.len());
    for &i in indices {
        let start = i.checked_mul(chunk_size).filter(|s| *s < len).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "chunk index past the end of the file")
        })?;
        let n = chunk_size.min(len - start) as usize;
        let mut buf = vec![0u8; n];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf)?;
        out.push((i, buf));
    }
    Ok(out)
}

/// The lowercase hex sha256 of every `chunk_size` slice of the file, in order.
/// What the whole-program digest is built from — inside the signed module
/// (`cloak::certify`), which also seals the answer; this repository carries
/// neither the formula's binding to a challenge nor the key.
fn chunk_hashes(path: &std::path::Path, chunk_size: u64) -> std::io::Result<Vec<String>> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut out = Vec::new();
    let mut buf = vec![0u8; chunk_size as usize];
    loop {
        let mut n = 0;
        while n < buf.len() {
            let got = file.read(&mut buf[n..])?;
            if got == 0 {
                break;
            }
            n += got;
        }
        if n == 0 {
            break;
        }
        out.push(hex_lower(&Sha256::digest(&buf[..n])));
        if n < buf.len() {
            break;
        }
    }
    Ok(out)
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Answer an executable challenge: the requested slices of the program that is
/// running, sent back for the server to compare with the official release's
/// per-slice hashes. Proves this machine had the official bytes — not, on its
/// own, that those bytes are what runs.
async fn answer_challenge(state: &AppState, ch: &Value) -> R<Value> {
    let id = ch["id"].as_i64().ok_or_else(|| err("challenge without id"))?;
    let nonce = ch["nonce"].as_str().unwrap_or_default().to_string();
    let subscription = subscription_answer(state, ch, id, &nonce).await;
    let path = format!("/api/v1/certification-challenges/{id}");
    if ch["chunk_size"].as_u64() == Some(0) && ch["subscription_sample"].is_object() {
        let body = json!({ "nonce": nonce, "chunks": [], "subscription": subscription });
        return authed(state, reqwest::Method::POST, &path, Some(body)).await;
    }
    let chunk_size = ch["chunk_size"].as_u64().filter(|n| *n > 0 && *n <= CHALLENGE_MAX_CHUNK);
    let chunk_size = chunk_size.ok_or_else(|| err("challenge chunk size out of range"))?;
    let indices: Vec<u64> = ch["indices"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
    if indices.is_empty() || indices.len() > CHALLENGE_MAX_PICKS {
        return Err(err("challenge indices out of range"));
    }
    let (chunks, hashes) = tokio::task::spawn_blocking(move || {
        let path = std::env::current_exe()?;
        let chunks = read_chunks(&path, chunk_size, &indices)?;
        let hashes = chunk_hashes(&path, chunk_size)?;
        Ok::<_, std::io::Error>((chunks, hashes))
    })
    .await
    .map_err(|e| err(e.to_string()))?
    .map_err(|e| err(e.to_string()))?;
    let picks: Vec<asale_client_core::cloak::CertPick> = chunks
        .iter()
        .map(|(index, data)| {
            use sha2::{Digest, Sha256};
            asale_client_core::cloak::CertPick { index: *index, sha256: hex_lower(&Sha256::digest(data)) }
        })
        .collect();
    use base64::Engine as _;
    let chunks: Vec<Value> = chunks
        .into_iter()
        .map(|(index, data)| json!({ "index": index, "data": base64::engine::general_purpose::STANDARD.encode(data) }))
        .collect();
    // Which process answered: checked against the session holding this
    // device's selling connection, so a copy run elsewhere is told apart. The
    // digest and its seal come from the signed module; without one, no process
    // proof is sent and the server grades the answer as unbound.
    let me = asale_client_core::ws::process_identity();
    let question = asale_client_core::cloak::CertQuestion {
        challenge_id: id,
        nonce: nonce.clone(),
        chunk_hashes: hashes,
        picks,
        pid: me.pid,
        started_at: me.started_at_ms,
        session_id: me.session_id.clone().unwrap_or_default(),
    };
    let process = match asale_client_core::cloak::certify(question).await {
        Some(Ok(a)) => json!({
            "pid": me.pid, "started_at": me.started_at_ms, "session_id": me.session_id,
            "whole": a.whole, "seal": a.seal,
        }),
        Some(Err(e)) => {
            tracing::warn!(challenge = id, "certification answer not sealed: {e}");
            Value::Null
        }
        None => Value::Null,
    };
    let body = json!({ "nonce": nonce, "chunks": chunks, "process": process, "subscription": subscription });
    authed(state, reqwest::Method::POST, &path, Some(body)).await
}

async fn subscription_answer(state: &AppState, challenge: &Value, id: i64, nonce: &str) -> Option<Value> {
    let provider = challenge["subscription_sample"]["provider"].as_str()?;
    let model = challenge["subscription_sample"]["model"].as_str()?;
    let session = asale_client_core::ws::process_identity().session_id?;
    if !asale_client_core::cloak::available() {
        return None;
    }
    let accounts = crate::publisher::lane_account_observations(&state.store, &state.pool, provider, model).await;
    let mut answer = asale_client_core::cloak::certify_subscription(json!({
        "challenge_id": id, "nonce": nonce, "session_id": session, "provider": provider, "model": model, "accounts": accounts,
    })).await?;
    answer.as_object_mut()?.insert("session_id".to_string(), json!(session));
    Some(answer)
}

/// Answer every open challenge the server holds for this device — how a
/// re-challenge an administrator issues during review reaches it. Returns how
/// many answers were accepted; one that fails is logged and the rest go on.
pub async fn answer_pending_challenges(state: &AppState) -> R<usize> {
    let path = format!("/api/v1/certification-challenges/pending?device_id={}", urlencoding_simple(&state.device_id()));
    let v = authed(state, reqwest::Method::GET, &path, None).await?;
    let mut answered = 0;
    for ch in v["challenges"].as_array().into_iter().flatten() {
        match answer_challenge(state, ch).await {
            Ok(r) => {
                tracing::info!(challenge = ch["id"].as_i64(), outcome = r["outcome"].as_str(), "certification re-challenge answered");
                answered += 1;
            }
            Err(e) => tracing::warn!(challenge = ch["id"].as_i64(), "certification re-challenge not answered: {e}"),
        }
    }
    Ok(answered)
}

/// Withdraw a pending application, or give up a granted certification.
/// `device_id` defaults to this device.
pub async fn certification_withdraw(state: &AppState, device_id: Option<String>) -> R<Value> {
    let id = device_id.filter(|id| !id.trim().is_empty()).unwrap_or_else(|| state.device_id());
    let path = format!("/api/v1/certifications/{}", urlencoding_simple(&id));
    authed(state, reqwest::Method::DELETE, &path, None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_requested_chunks_including_a_short_last_one() {
        let dir = std::env::temp_dir().join(format!("asale-chunks-{}", std::process::id()));
        let data: Vec<u8> = (0..250u32).map(|i| i as u8).collect();
        std::fs::write(&dir, &data).unwrap();
        let got = read_chunks(&dir, 100, &[2, 0]).unwrap();
        assert_eq!(got[0], (2, data[200..].to_vec()));
        assert_eq!(got[1], (0, data[..100].to_vec()));
        assert!(read_chunks(&dir, 100, &[3]).is_err());
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn chunk_hashes_cover_the_file_in_order() {
        use sha2::{Digest, Sha256};
        let path = std::env::temp_dir().join(format!("asale-whole-{}", std::process::id()));
        let data: Vec<u8> = (0..250u32).map(|i| i as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let want: Vec<String> = data.chunks(100).map(|c| hex_lower(&Sha256::digest(c))).collect();
        assert_eq!(chunk_hashes(&path, 100).unwrap(), want);
        // An exact multiple of the slice size has no empty trailing slice.
        std::fs::write(&path, &data[..200]).unwrap();
        assert_eq!(chunk_hashes(&path, 100).unwrap().len(), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_proxy_url_is_reduced_to_host_and_port() {
        assert_eq!(redact_proxy("http://127.0.0.1:7890"), "127.0.0.1:7890");
        assert_eq!(redact_proxy("  socks5h://Proxy.Example.com:1080/  "), "proxy.example.com:1080");
        assert_eq!(redact_proxy("proxy.example.com:3128"), "proxy.example.com:3128");
        assert_eq!(redact_proxy("http://[::1]:1080/pac?x=1#frag"), "[::1]:1080");
        assert_eq!(redact_proxy("https://proxy.example.com"), "proxy.example.com");
    }

    /// The property the report rests on: whatever shape the credentials take,
    /// neither the user name nor any part of the password survives.
    #[test]
    fn a_proxy_url_never_keeps_its_credentials() {
        let cases = [
            ("http://alice:s3cret@proxy.example.com:8080", "proxy.example.com:8080"),
            ("http://alice:s3cret@proxy.example.com:8080/path?token=s3cret", "proxy.example.com:8080"),
            ("alice:s3cret@proxy.example.com:8080", "proxy.example.com:8080"),
            ("http://alice@proxy.example.com", "proxy.example.com"),
            // Percent-encoded and raw `@` in the password.
            ("http://alice:s3%40cret@proxy.example.com:8080", "proxy.example.com:8080"),
            ("http://alice:s3@cret@proxy.example.com:8080", "proxy.example.com:8080"),
            // A raw `/`, `?` or `#` in the password must not end the authority early.
            ("http://alice:s3/cret@proxy.example.com:8080", "proxy.example.com:8080"),
            ("http://alice:s3?cret@proxy.example.com:8080", "proxy.example.com:8080"),
            ("http://alice:s3#cret@proxy.example.com:8080/x", "proxy.example.com:8080"),
            ("socks5://alice:s3cret@[2001:db8::1]:1080", "[2001:db8::1]:1080"),
        ];
        for (raw, want) in cases {
            let got = redact_proxy(raw);
            assert_eq!(got, want, "{raw}");
            assert!(!got.contains("alice") && !got.contains("cret") && !got.contains('@'), "{raw} → {got}");
        }
    }

    #[test]
    fn a_value_that_is_not_a_host_is_dropped_rather_than_echoed() {
        assert_eq!(redact_proxy(""), "");
        assert_eq!(redact_proxy("   "), "");
        assert_eq!(redact_proxy("http://"), "");
        assert_eq!(redact_proxy("not a proxy at all"), "");
        assert_eq!(redact_proxy("http://alice:s3 cret@"), "");
    }

    #[test]
    fn no_proxy_entries_are_reduced_one_by_one() {
        assert_eq!(redact_no_proxy("localhost, 127.0.0.1 ,.internal.example.com,*"), "localhost,127.0.0.1,.internal.example.com,*");
        assert_eq!(redact_no_proxy("http://alice:s3cret@intranet.example.com/x, ,bad entry"), "intranet.example.com");
        assert_eq!(redact_no_proxy(""), "");
        let long = (0..100).map(|i| format!("h{i}.example.com")).collect::<Vec<_>>().join(",");
        assert_eq!(redact_no_proxy(&long).split(',').count(), NO_PROXY_MAX);
    }

    #[test]
    fn an_upstream_is_reduced_to_scheme_and_host() {
        assert_eq!(origin_of("https://api.anthropic.com").as_deref(), Some("https://api.anthropic.com"));
        assert_eq!(origin_of("https://chatgpt.com/backend-api/codex").as_deref(), Some("https://chatgpt.com"));
        assert_eq!(origin_of("HTTPS://Relay.Example.com:8443/v1?key=sk-secret#x").as_deref(), Some("https://relay.example.com:8443"));
        assert_eq!(origin_of("https://sk-secret:x@relay.example.com/v1").as_deref(), Some("https://relay.example.com"));
        assert_eq!(origin_of("http://[::1]:8080/v1").as_deref(), Some("http://[::1]:8080"));
        assert_eq!(origin_of(""), None);
        assert_eq!(origin_of("relay.example.com/v1"), None);
        assert_eq!(origin_of("https://"), None);
        for url in ["https://sk-secret:x@relay.example.com/v1", "https://relay.example.com/v1?key=sk-secret"] {
            assert!(!origin_of(url).unwrap().contains("secret"), "{url}");
        }
    }

    #[test]
    fn only_set_proxy_variables_are_reported_and_all_are_redacted() {
        let report = proxy_report(
            [
                ("HTTPS_PROXY", "http://alice:s3cret@proxy.example.com:8080".to_string()),
                ("http_proxy", "  ".to_string()),
                ("NO_PROXY", "localhost,alice:s3cret@intranet.example.com".to_string()),
                ("no_proxy", "localhost".to_string()),
            ]
            .into_iter(),
        );
        assert_eq!(
            Value::Object(report.clone()),
            json!({
                "HTTPS_PROXY": "proxy.example.com:8080",
                "NO_PROXY": "localhost,intranet.example.com",
                "no_proxy": "localhost",
            })
        );
        assert!(!Value::Object(report).to_string().contains("s3cret"));
    }

    #[test]
    fn upstreams_are_grouped_by_provider_without_duplicates_or_paths() {
        let origins = provider_origins(
            [
                ("claude".to_string(), "https://api.anthropic.com".to_string()),
                ("claude".to_string(), "https://api.anthropic.com".to_string()),
                ("custom".to_string(), "https://b.example.com/v1?key=sk-secret".to_string()),
                ("custom".to_string(), "https://sk-secret@a.example.com/v1".to_string()),
                ("custom".to_string(), "".to_string()),
            ]
            .into_iter(),
        );
        assert_eq!(
            serde_json::to_value(&origins).unwrap(),
            json!({
                "claude": ["https://api.anthropic.com"],
                "custom": ["https://a.example.com", "https://b.example.com"],
            })
        );
    }

    /// The report is built from a literal, so this pins the literal to the
    /// contract: the keys the UI lists are the keys that exist.
    #[test]
    fn a_report_is_cut_down_to_the_published_keys() {
        let full: Map<String, Value> = REPORT_KEYS.iter().map(|k| (k.to_string(), json!("x"))).collect();
        let mut padded = full.clone();
        padded.insert("hostname".into(), json!("alices-macbook"));
        padded.insert("username".into(), json!("alice"));
        assert_eq!(published_only(&Value::Object(padded)), Some(Value::Object(full)));
        assert_eq!(published_only(&json!({"hostname": "alices-macbook"})), None);
        assert_eq!(published_only(&json!("os=macos")), None);
        assert_eq!(published_only(&json!({})), None);
    }

    #[test]
    fn a_build_names_its_channel_and_claims_no_attestation() {
        // Unlabelled is a development build; only packaging says otherwise.
        assert_eq!(channel_of(None), "dev");
        assert_eq!(channel_of(Some("")), "dev");
        assert_eq!(channel_of(Some("  ")), "dev");
        assert_eq!(channel_of(Some("release")), "release");
        assert!(!build().channel().is_empty());
        assert_eq!(build().attest(&json!({"os": "macos"})), None);
    }

    #[test]
    fn os_version_is_a_single_short_line() {
        let v = os_version();
        assert!(!v.contains('\n') && v.chars().count() <= 200, "{v:?}");
    }
}

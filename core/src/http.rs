//! Outbound HTTP clients, split by destination.
//!
//! Provider endpoints (Anthropic / OpenAI / Google) are geo-restricted. From a
//! blocked region `api.anthropic.com` answers *every* request — including the
//! unauthenticated OAuth token endpoint — with
//! `403 {"error":{"type":"forbidden","message":"Request not allowed"}}`, which
//! surfaced as `refresh response missing access_token` in the refresh loop.
//!
//! Users in those regions run a local proxy, but nothing was routing us through
//! it: the daemon is normally launched from the desktop shell (Tauri/launchd),
//! which inherits none of the shell's `https_proxy`, and reqwest is built with
//! `default-features = false`, which drops the macOS system-proxy reader. Both
//! holes together meant every provider call dialled direct.
//!
//! Two clients come out of this, differing only in *who decides the proxy*:
//!
//!   - [`upstream`] — provider calls. Follows the user's saved [`ProxyPref`],
//!     falling back to the environment and then the OS.
//!   - [`plain`] — asale's own server and anything on this machine. Follows the
//!     environment/OS only: the proxy a user picks for providers must not
//!     silently redirect our control traffic, but it may still be the only way
//!     out of a restricted network, so we do not force it off either.
//!
//! Both exclude loopback unconditionally. Left to itself reqwest sends even
//! `127.0.0.1` through `http_proxy`, which is never what anyone means.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, RwLock};
use std::time::Duration;

/// Explicit upstream proxy override, e.g. `http://127.0.0.1:7890`. The values
/// `off` / `none` / `direct` force a direct connection. Set in the environment,
/// it outranks the saved preference while upstream proxy is enabled.
pub const PROXY_ENV: &str = "ASALE_UPSTREAM_PROXY";

/// Env vars consulted for a proxy, in precedence order.
const PROXY_KEYS: [&str; 7] =
    [PROXY_ENV, "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY", "http_proxy", "HTTP_PROXY"];

/// Hosts never sent through a proxy, whatever the environment says.
const LOCAL_NO_PROXY: &str = "localhost,127.0.0.1,::1";

const UA: &str = concat!("asale-client/", env!("CARGO_PKG_VERSION"));

/// This build's version, as the platform's minimum-version gate sees it.
///
/// The whole workspace shares one version (`[workspace.package]`), so the crate
/// this is compiled into does not matter — but it is exported so the daemon and
/// the shell report the same number the header does, rather than each reading
/// its own `CARGO_PKG_VERSION` and drifting apart on a partial release.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How the user wants provider traffic routed. Persisted by the daemon and
/// mirrored here so every call site sees the change without a restart.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProxyPref {
    /// Follow the environment, then the OS proxy settings.
    #[default]
    Auto,
    /// Never proxy, even when the environment names one.
    Direct,
    /// Always use this proxy URL.
    Manual(String),
}

impl ProxyPref {
    /// Decode the persisted form: absent/empty → auto, `off` → direct, else a URL.
    pub fn from_setting(v: Option<&str>) -> ProxyPref {
        match v.map(str::trim).filter(|s| !s.is_empty()) {
            None => ProxyPref::Auto,
            Some(s) if is_off(s) => ProxyPref::Direct,
            Some(s) if s.eq_ignore_ascii_case("auto") => ProxyPref::Auto,
            Some(s) => ProxyPref::Manual(s.to_string()),
        }
    }

    /// Encode for the settings table (round-trips through `from_setting`).
    pub fn to_setting(&self) -> String {
        match self {
            ProxyPref::Auto => "auto".into(),
            ProxyPref::Direct => "off".into(),
            ProxyPref::Manual(u) => u.clone(),
        }
    }

    /// Stable tag for the UI's three-way selector.
    pub fn mode(&self) -> &'static str {
        match self {
            ProxyPref::Auto => "auto",
            ProxyPref::Direct => "off",
            ProxyPref::Manual(_) => "manual",
        }
    }
}

fn is_off(s: &str) -> bool {
    matches!(s.to_ascii_lowercase().as_str(), "off" | "none" | "direct")
}

static PROXY_ENABLED: AtomicBool = AtomicBool::new(false);
static PREF: RwLock<ProxyPref> = RwLock::new(ProxyPref::Auto);
/// Cached OS lookup: `None` = not probed yet, `Some(v)` = probed, `v` = result.
static SYSTEM: RwLock<Option<Option<String>>> = RwLock::new(None);
/// Cached clients, each tagged with the proxy it was built for so a preference
/// change rebuilds instead of serving a stale route.
static UPSTREAM: RwLock<Option<(Option<String>, reqwest::Client)>> = RwLock::new(None);
type SaleClients = HashMap<(Option<String>, bool, bool), reqwest::Client>;
static SALE: LazyLock<RwLock<SaleClients>> = LazyLock::new(|| RwLock::new(HashMap::new()));
static MARKET: RwLock<Option<(Option<String>, reqwest::Client)>> = RwLock::new(None);
static PLAIN: RwLock<Option<(Option<String>, reqwest::Client)>> = RwLock::new(None);

#[cfg(test)]
pub(crate) fn enable_proxy_for_test() -> impl Drop {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    struct Restore {
        _lock: std::sync::MutexGuard<'static, ()>,
        was_enabled: bool,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            set_proxy_enabled(self.was_enabled);
        }
    }
    let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let was_enabled = proxy_enabled();
    set_proxy_enabled(true);
    Restore { _lock: lock, was_enabled }
}

/// Apply a preference (the daemon calls this at startup and on every save).
/// Also drops the cached OS lookup, so switching back to auto re-probes.
pub fn set_preference(pref: ProxyPref) {
    *PREF.write().unwrap() = pref;
    *SYSTEM.write().unwrap() = None;
}

/// Control proxy routing for all provider and seller requests.
pub fn set_proxy_enabled(enabled: bool) {
    PROXY_ENABLED.store(enabled, Ordering::Release);
}

pub fn proxy_enabled() -> bool {
    PROXY_ENABLED.load(Ordering::Acquire)
}

/// The saved preference.
pub fn preference() -> ProxyPref {
    PREF.read().unwrap().clone()
}

/// True when `PROXY_ENV` is set, i.e. the environment is overriding whatever
/// the user picked in the UI. The UI shows this so the setting never looks
/// silently ignored.
pub fn env_override() -> Option<String> {
    let v = std::env::var(PROXY_ENV).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())?;
    Some(if is_off(&v) { "off".to_string() } else { v })
}

/// The proxy provider calls go through, or `None` for direct.
pub fn upstream_proxy() -> Option<String> {
    if !proxy_enabled() {
        return None;
    }
    if let Some(v) = env_override() {
        return (!is_off(&v)).then_some(v);
    }
    match preference() {
        ProxyPref::Direct => None,
        ProxyPref::Manual(url) => Some(url),
        ProxyPref::Auto => ambient_proxy(),
    }
}

/// What [`ProxyPref::Auto`] would resolve to. Distinct from [`upstream_proxy`],
/// which answers for the preference actually in force — a caller testing "would
/// auto work?" must not be told about the `Direct` that is saved today.
pub fn auto_proxy() -> Option<String> {
    ambient_proxy()
}

/// The proxy asale's own traffic goes through: environment/OS only.
pub fn plain_proxy() -> Option<String> {
    ambient_proxy()
}

/// Environment first, then the OS. The OS step is what makes a GUI launch work:
/// the desktop shell starts the daemon with none of the shell's exports, so the
/// variables a user set in their terminal simply are not there.
fn ambient_proxy() -> Option<String> {
    for key in PROXY_KEYS {
        let Some(v) = std::env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) else {
            continue;
        };
        if key == PROXY_ENV && is_off(&v) {
            return None;
        }
        return Some(v);
    }
    cached_system_proxy()
}

fn cached_system_proxy() -> Option<String> {
    if let Some(hit) = SYSTEM.read().unwrap().as_ref() {
        return hit.clone();
    }
    // Probed outside the lock: `scutil` is a subprocess and this runs on the
    // request path.
    let found = system_proxy();
    *SYSTEM.write().unwrap() = Some(found.clone());
    found
}

/// The shared client for provider (upstream) calls.
pub fn upstream() -> reqwest::Client {
    cached(&UPSTREAM, upstream_proxy(), false, false)
}

/// Use a subscription's explicit route, or inherit the client setting.
pub fn for_subscription(pref: &ProxyPref) -> reqwest::Client {
    let inherits = *pref == ProxyPref::Auto;
    routed_client(subscription_proxy(pref), true, inherits)
}

fn subscription_proxy(pref: &ProxyPref) -> Option<String> {
    if !proxy_enabled() {
        return None;
    }
    match pref {
        ProxyPref::Auto => upstream_proxy(),
        ProxyPref::Direct => None,
        ProxyPref::Manual(url) => Some(manual_account_proxy(url)),
    }
}

fn manual_account_proxy(url: &str) -> String {
    // Let the proxy resolve the provider's hostname for an account SOCKS route.
    match url.strip_prefix("socks5://") {
        Some(address) => format!("socks5h://{address}"),
        None => url.to_owned(),
    }
}

/// Choose the upstream client for a market lease. Explicit account settings
/// apply independently, while Auto uses the environment and OS proxy.
pub fn for_sale(pref: &ProxyPref) -> reqwest::Client {
    sale_client(pref, true)
}

/// Antigravity uses the subscription route and treats redirects as responses.
pub fn for_antigravity(pref: &ProxyPref) -> reqwest::Client {
    routed_client(subscription_proxy(pref), false, *pref == ProxyPref::Auto)
}

fn sale_client(pref: &ProxyPref, follow_redirects: bool) -> reqwest::Client {
    if !proxy_enabled() {
        return routed_client(None, follow_redirects, false);
    }
    let proxy = match pref {
        ProxyPref::Auto => ambient_proxy(),
        ProxyPref::Direct => None,
        ProxyPref::Manual(url) => Some(manual_account_proxy(url)),
    };
    routed_client(proxy, follow_redirects, true)
}

fn routed_client(proxy: Option<String>, follow_redirects: bool, honor_no_proxy_env: bool) -> reqwest::Client {
    let key = (proxy, follow_redirects, honor_no_proxy_env);
    if let Some(client) = SALE.read().unwrap().get(&key) {
        return client.clone();
    }
    let mut clients = SALE.write().unwrap();
    // Bound the number of retained clients when an operator rotates proxy URLs.
    if clients.len() >= 32 && !clients.contains_key(&key) {
        clients.clear();
    }
    clients
        .entry(key)
        .or_insert_with_key(|(url, follow, honor_no_proxy_env)| {
            build_inner(url.as_deref(), false, *follow, *honor_no_proxy_env, false)
        })
        .clone()
}

/// The shared client for asale's own server and loopback services.
pub fn plain() -> reqwest::Client {
    cached(&PLAIN, plain_proxy(), true, false)
}

/// Only market JSON opts into decoding. Relays and signed downloads need the original bytes.
pub fn market() -> reqwest::Client {
    cached(&MARKET, plain_proxy(), true, true)
}

fn cached(
    slot: &RwLock<Option<(Option<String>, reqwest::Client)>>,
    want: Option<String>,
    identify_to_asale: bool,
    gzip: bool,
) -> reqwest::Client {
    if let Some((have, client)) = slot.read().unwrap().as_ref() {
        if *have == want {
            return client.clone();
        }
    }
    let client = build_inner(want.as_deref(), identify_to_asale, true, true, gzip);
    *slot.write().unwrap() = Some((want, client.clone()));
    client
}

/// Build a client for `proxy` (exposed so a candidate proxy can be tested
/// before it is saved).
pub fn build(proxy: Option<&str>) -> reqwest::Client {
    // A probe, not a call to asale — nothing should be told our version by it.
    build_inner(proxy, false, true, true, false)
}

/// `identify_to_asale` adds the version header the platform's minimum-version
/// gate reads. Only for asale's own hosts: a provider has no use for our build
/// number, and every header we add to a provider request is one more thing that
/// can differ from what their SDK sends and trip an anti-abuse heuristic.
fn build_inner(
    proxy: Option<&str>, identify_to_asale: bool, follow_redirects: bool, honor_no_proxy_env: bool,
    gzip: bool,
) -> reqwest::Client {
    // `.no_proxy()` first: left to itself reqwest re-reads `https_proxy` & co.
    // and would quietly proxy a connection we resolved as direct, making
    // "off" a lie. Resolution above is the authority, not reqwest.
    let mut b = reqwest::Client::builder().gzip(gzip).user_agent(UA).connect_timeout(Duration::from_secs(20)).no_proxy();
    if !follow_redirects {
        b = b.redirect(reqwest::redirect::Policy::none());
    }
    if identify_to_asale {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert(
            reqwest::header::HeaderName::from_static(asale_protocol::frame::H_CLIENT_VERSION),
            reqwest::header::HeaderValue::from_static(VERSION),
        );
        b = b.default_headers(h);
    }
    if let Some(url) = proxy {
        match reqwest::Proxy::all(url) {
            Ok(p) => b = b.proxy(p.no_proxy(no_proxy(honor_no_proxy_env))),
            // A bad proxy string must not take the daemon down: fall back to
            // direct and say so, since that is the state that then fails.
            Err(_) => tracing::warn!("ignoring an invalid proxy address"),
        }
    }
    b.build().unwrap_or_else(|e| {
        tracing::warn!("http client build failed ({e}); falling back to defaults");
        let mut fallback = reqwest::Client::builder().gzip(gzip).no_proxy();
        if !follow_redirects {
            fallback = fallback.redirect(reqwest::redirect::Policy::none());
        }
        fallback.build().expect("default direct HTTP client")
    })
}

/// Reject a proxy URL before it is saved, so a typo cannot silently strand the
/// daemon on a route nothing can reach.
pub fn validate(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("proxy address is empty".into());
    }
    let scheme = url.split("://").next().unwrap_or("");
    if !url.contains("://") || !matches!(scheme, "http" | "https" | "socks5" | "socks5h") {
        return Err("proxy address must start with http://, https://, socks5:// or socks5h://".into());
    }
    reqwest::Proxy::all(url).map(|_| ()).map_err(|_| "proxy address is invalid".into())
}

/// Loopback is always excluded. An explicit subscription route overrides ambient exclusions.
fn no_proxy(honor_env: bool) -> Option<reqwest::NoProxy> {
    let mut list = LOCAL_NO_PROXY.to_string();
    if honor_env {
        if let Ok(env) = std::env::var("no_proxy").or_else(|_| std::env::var("NO_PROXY")) {
            list.push(',');
            list.push_str(&env);
        }
    }
    reqwest::NoProxy::from_string(&list)
}

/// The OS-level HTTP(S) proxy, if one is enabled.
///
/// Read via `scutil`(1) rather than reqwest's `macos-system-configuration`
/// feature on purpose: that feature applies to *every* client in the process
/// and offers no way to exempt one.
#[cfg(target_os = "macos")]
fn system_proxy() -> Option<String> {
    let out = std::process::Command::new("scutil").arg("--proxy").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let field = |k: &str| -> Option<String> {
        text.lines().find_map(|l| {
            let (name, value) = l.split_once(':')?;
            (name.trim() == k).then(|| value.trim().to_string())
        })
    };
    // HTTPS first: it is the one that carries our CONNECT tunnels.
    for (enable, host, port) in [("HTTPSEnable", "HTTPSProxy", "HTTPSPort"), ("HTTPEnable", "HTTPProxy", "HTTPPort")] {
        if field(enable).as_deref() != Some("1") {
            continue;
        }
        let (Some(host), Some(port)) = (field(host), field(port)) else { continue };
        if host.is_empty() || port.is_empty() {
            continue;
        }
        return Some(format!("http://{host}:{port}"));
    }
    None
}

/// The OS-level HTTP(S) proxy on Windows: WinINET's per-user settings, which is
/// where Clash / v2rayN / Shadowsocks & co. write when the user ticks "system
/// proxy". Unix's `https_proxy` convention does not exist here — nothing exports
/// it globally — so without this read a GUI-launched daemon has no way at all to
/// learn about the proxy the whole machine is already using, and every provider
/// call dials direct into a block.
///
/// Read through `reg.exe` for the same reason macOS shells out to `scutil`: it
/// keeps a platform-only registry dependency out of a crate every target builds.
#[cfg(target_os = "windows")]
fn system_proxy() -> Option<String> {
    use std::os::windows::process::CommandExt;
    /// Without it the probe flashes a console window on the GUI build.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let out = std::process::Command::new("reg.exe")
        .args(["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    // Rows look like `    ProxyEnable    REG_DWORD    0x1`. Only ASCII names and
    // values are read, so a non-UTF-8 console codepage cannot corrupt them.
    let text = String::from_utf8_lossy(&out.stdout);
    let value = |name: &str| -> Option<String> {
        text.lines().find_map(|line| {
            let mut cols = line.split_whitespace();
            if cols.next()? != name {
                return None;
            }
            cols.next()?; // the REG_* type column
            let rest = cols.collect::<Vec<_>>().join(" ");
            (!rest.is_empty()).then_some(rest)
        })
    };
    if value("ProxyEnable").as_deref() != Some("0x1") {
        return None;
    }
    normalize_win_proxy(&value("ProxyServer")?)
}

/// WinINET stores either one bare `host:port` used for every scheme, or a
/// `scheme=host:port;…` list. HTTPS is preferred over HTTP for the same reason
/// as on macOS: it is the entry that carries our CONNECT tunnels.
#[cfg(target_os = "windows")]
fn normalize_win_proxy(raw: &str) -> Option<String> {
    fn with_scheme(host_port: &str) -> String {
        if host_port.contains("://") {
            host_port.to_string()
        } else {
            format!("http://{host_port}")
        }
    }

    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if !raw.contains('=') {
        return Some(with_scheme(raw));
    }
    let entry = |key: &str| {
        raw.split(';').find_map(|part| part.trim().strip_prefix(key)).map(str::trim).filter(|v| !v.is_empty())
    };
    // `socks=` is deliberately skipped: WinINET records a bare host:port there
    // and not which SOCKS version it speaks, so picking one would route provider
    // traffic into a tunnel that may not understand it.
    entry("https=").or_else(|| entry("http=")).map(with_scheme)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn system_proxy() -> Option<String> {
    // Linux: the env vars above really are the convention; nothing else to read.
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clear_env() {
        for k in PROXY_KEYS {
            std::env::remove_var(k);
        }
    }

    /// Env and the preference are process-global, so the cases share one test.
    #[test]
    fn resolution_order() {
        let _proxy = enable_proxy_for_test();
        clear_env();
        set_preference(ProxyPref::Auto);
        // With nothing set the OS decides (possibly "none"); asserting a fixed
        // value here would depend on the dev machine.
        assert_eq!(upstream_proxy(), ambient_proxy(), "auto + no env → whatever the OS says");

        std::env::set_var("http_proxy", "http://127.0.0.1:7890");
        assert_eq!(upstream_proxy().as_deref(), Some("http://127.0.0.1:7890"));

        std::env::set_var("https_proxy", "http://127.0.0.1:1080");
        assert_eq!(upstream_proxy().as_deref(), Some("http://127.0.0.1:1080"), "https_proxy outranks http_proxy");

        // A saved preference beats the ambient environment...
        set_preference(ProxyPref::Manual("http://127.0.0.1:2222".into()));
        assert_eq!(upstream_proxy().as_deref(), Some("http://127.0.0.1:2222"));
        assert_eq!(subscription_proxy(&ProxyPref::Auto), upstream_proxy());
        assert_eq!(subscription_proxy(&ProxyPref::Direct), None);
        let account = ProxyPref::Manual("socks5://127.0.0.1:4444".into());
        assert_eq!(subscription_proxy(&account).as_deref(), Some("socks5h://127.0.0.1:4444"));
        set_preference(ProxyPref::Direct);
        assert_eq!(upstream_proxy(), None, "an explicit 'direct' is not overridden by env proxies");
        assert_eq!(subscription_proxy(&ProxyPref::Auto), None);
        assert_eq!(subscription_proxy(&account).as_deref(), Some("socks5h://127.0.0.1:4444"));

        // ...but asale's own traffic keeps following the environment,
        assert_eq!(plain_proxy().as_deref(), Some("http://127.0.0.1:1080"), "the UI setting is provider-only");
        // ...and "what would auto do?" stays answerable while Direct is saved,
        // so the Settings page can test a mode before committing to it.
        assert_eq!(auto_proxy().as_deref(), Some("http://127.0.0.1:1080"));

        // ...and the env escape hatch beats the saved preference either way.
        std::env::set_var(PROXY_ENV, "http://127.0.0.1:3333");
        assert_eq!(upstream_proxy().as_deref(), Some("http://127.0.0.1:3333"));
        assert_eq!(subscription_proxy(&ProxyPref::Auto), upstream_proxy());
        assert_eq!(subscription_proxy(&ProxyPref::Direct), None);
        assert_eq!(subscription_proxy(&account).as_deref(), Some("socks5h://127.0.0.1:4444"));
        std::env::set_var(PROXY_ENV, "off");
        set_preference(ProxyPref::Manual("http://127.0.0.1:2222".into()));
        assert_eq!(upstream_proxy(), None, "env opt-out wins over a saved proxy");

        std::env::set_var(PROXY_ENV, "http://127.0.0.1:3333");
        set_proxy_enabled(false);
        assert_eq!(upstream_proxy(), None, "the switch overrides the upstream environment proxy");
        assert_eq!(subscription_proxy(&account), None, "manual account proxies are disabled too");
        set_proxy_enabled(true);
        assert_eq!(upstream_proxy().as_deref(), Some("http://127.0.0.1:3333"));
        assert_eq!(subscription_proxy(&account).as_deref(), Some("socks5h://127.0.0.1:4444"));

        clear_env();
        set_preference(ProxyPref::Auto);
    }

    #[test]
    fn preference_round_trips_through_the_settings_table() {
        for pref in
            [ProxyPref::Auto, ProxyPref::Direct, ProxyPref::Manual("http://127.0.0.1:7890".into())]
        {
            assert_eq!(ProxyPref::from_setting(Some(&pref.to_setting())), pref);
        }
        assert_eq!(ProxyPref::from_setting(None), ProxyPref::Auto, "unset → auto");
        assert_eq!(ProxyPref::from_setting(Some("  ")), ProxyPref::Auto, "blank → auto");
        assert_eq!(ProxyPref::from_setting(Some("none")), ProxyPref::Direct);
    }

    /// The forms WinINET actually writes, taken from a machine with Clash on.
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_proxy_values_normalize_to_a_url() {
        assert_eq!(normalize_win_proxy("127.0.0.1:7890").as_deref(), Some("http://127.0.0.1:7890"), "bare host:port");
        assert_eq!(
            normalize_win_proxy("http=127.0.0.1:7890;https=127.0.0.1:7891").as_deref(),
            Some("http://127.0.0.1:7891"),
            "https= outranks http=, matching the macOS reader"
        );
        assert_eq!(
            normalize_win_proxy("http=127.0.0.1:7890;ftp=127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7890"),
            "http= when there is no https="
        );
        assert_eq!(normalize_win_proxy("socks=127.0.0.1:7891"), None, "socks alone: version unknown, stay direct");
        assert_eq!(normalize_win_proxy(""), None);
        assert_eq!(normalize_win_proxy("   "), None);
    }

    #[test]
    fn validate_rejects_what_would_strand_the_daemon() {
        assert!(validate("http://127.0.0.1:7890").is_ok());
        assert!(validate("socks5://127.0.0.1:1080").is_ok());
        assert!(validate("socks5h://127.0.0.1:1080").is_ok());
        assert!(validate("").is_err(), "empty");
        assert!(validate("127.0.0.1:7890").is_err(), "no scheme");
        assert!(validate("ftp://127.0.0.1:21").is_err(), "unsupported scheme");
    }

    #[tokio::test]
    async fn manual_sell_socks5_sends_destination_name_through_authenticated_proxy() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let _proxy = enable_proxy_for_test();
        const DESTINATION: &str = "sale-provider.invalid";
        for scheme in ["socks5", "socks5h"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let client = for_antigravity(&ProxyPref::Manual(format!("{scheme}://user:pass@{address}")));

            let check_proxy = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                assert_eq!(socket.read_u8().await.unwrap(), 5);
                let method_count = socket.read_u8().await.unwrap() as usize;
                let mut methods = vec![0; method_count];
                socket.read_exact(&mut methods).await.unwrap();
                assert!(methods.contains(&2));
                socket.write_all(&[5, 2]).await.unwrap();

                let mut auth = [0; 11];
                socket.read_exact(&mut auth).await.unwrap();
                assert_eq!(&auth, b"\x01\x04user\x04pass");
                socket.write_all(&[1, 0]).await.unwrap();

                let mut request = [0; 5];
                socket.read_exact(&mut request).await.unwrap();
                assert_eq!(request, [5, 1, 0, 3, DESTINATION.len() as u8]);
                let mut host = vec![0; DESTINATION.len()];
                socket.read_exact(&mut host).await.unwrap();
                assert_eq!(host, DESTINATION.as_bytes());
                assert_eq!(socket.read_u16().await.unwrap(), 80);
                socket.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80]).await.unwrap();

                let mut headers = BufReader::new(&mut socket);
                let mut line = String::new();
                loop {
                    line.clear();
                    assert!(headers.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                socket.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await.unwrap();
                Ok::<_, reqwest::Error>(())
            };
            let send = client.get(format!("http://{DESTINATION}/")).send();
            let (_, response) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::try_join!(check_proxy, send)
            }).await.unwrap().unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
        }
    }

    #[tokio::test]
    async fn antigravity_client_does_not_follow_onboarding_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = for_antigravity(&ProxyPref::Direct);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            socket.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        });
        let response = client.post(format!("http://{address}/v1internal:onboardUser"))
            .bearer_auth("test").timeout(Duration::from_secs(2)).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        server.await.unwrap();
    }

    #[test]
    fn a_client_is_always_produced() {
        // Must degrade to direct rather than panic the refresh loop.
        let _ = build(Some("not a url"));
        let _ = build(None);
    }
}

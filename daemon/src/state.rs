//! Shared daemon state. Owned by the HTTP layer and every background task
//! (consumer proxy, publisher session, token-refresh loop, usage aggregation).

use crate::keychain;
use asale_client_core::config::ClientConfig;
use asale_client_core::store::LocalStore;
use asale_client_core::{AccountPool, DeviceIdentity, PublisherHandle, Strategy};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;

/// Result slot of an in-flight browser OAuth flow (two-step RPC: the frontend
/// opens `auth_url` and polls `oauth_result` with the flow id).
#[derive(Clone)]
pub enum FlowStatus {
    Pending,
    PendingSell {
        proxy: Option<asale_client_core::http::ProxyPref>,
        // A device-code flow has already used its proxy when the login URL arrives.
        proxy_locked: bool,
        cancel: tokio::sync::watch::Sender<bool>,
    },
    Saving,
    Done(serde_json::Value),
    /// Keeps the failure's translation key, not just its English text — the
    /// frontend renders an async flow's error the same way it renders a
    /// synchronous one (`commands::CmdError`).
    Failed(crate::commands::CmdError),
}

/// `(fetched_at, answer)` for [`AppState::capabilities`].
///
/// `None` — either as the whole option or as the inner answer — means "not
/// established": nobody has asked yet, nobody is signed in, or the server did
/// not answer. It is deliberately not the same as an answer listing nothing,
/// because the one thing a non-answer must never do is delete somebody's keys.
pub type CapabilityCache =
    Arc<RwLock<Option<(i64, Option<crate::commands::Capabilities>)>>>;

pub struct AppState {
    pub cfg: ClientConfig,
    pub store: Arc<LocalStore>,
    /// The asale consumer API key (mirrored into the proxy), kept in the
    /// encrypted on-disk secret store.
    pub asale_key: Arc<RwLock<Option<String>>>,
    /// The running publisher session (WS relay client), if publishing.
    pub publisher: Arc<RwLock<Option<PublisherHandle>>>,
    pub(crate) seller_module: tokio::sync::Mutex<asale_client_core::cloak::SellerModule>,
    /// Serializes publisher start/stop with device identity changes.
    pub(crate) publisher_lifecycle: tokio::sync::Mutex<()>,
    /// Request immediate reconciliation of the persisted sell switches.
    pub(crate) publish_wakeup: tokio::sync::Notify,
    /// Serialize metadata syncs so an older name cannot overwrite a newer save.
    pub(crate) client_identity_sync: tokio::sync::Mutex<()>,
    pub(crate) upstream_proxy_settings: tokio::sync::Mutex<()>,
    pub(crate) client_identity_wakeup: tokio::sync::Notify,
    /// Look for open certification challenges now (the gateway's nudge).
    pub(crate) certification_wakeup: Arc<tokio::sync::Notify>,
    /// Last address reported by the server, keyed to the local device id.
    pub(crate) client_identity_ip: RwLock<Option<(String, String)>>,
    /// Background token-refresh loop handle (runs while publishing).
    pub refresh_task: Arc<RwLock<Option<JoinHandle<()>>>>,
    /// Device Ed25519 identity (seed persisted in the encrypted secret store).
    /// Behind a lock because sign-out replaces it (M1) — read through
    /// [`AppState::identity`].
    pub identity: std::sync::RwLock<Arc<DeviceIdentity>>,
    /// device_id for this install; same story, read through [`AppState::device_id`].
    pub device_id: std::sync::RwLock<String>,
    /// Multi-account pool (spec §4) shared by the executor and consumer proxy.
    /// std Mutex: `TokenProvider` is a sync trait and holders never await.
    pub pool: Arc<std::sync::Mutex<AccountPool>>,
    pub(crate) recovery_checks: std::sync::Mutex<HashMap<String, std::time::Instant>>,
    /// Cache of live provider rate-limit windows (Claude `oauth/usage`), keyed
    /// by provider → (fetched_at unix secs, windows JSON array, or the reason the
    /// fetch failed). Avoids hammering the upstream usage endpoint on every
    /// Limits-page poll; failures are cached too, so an unreachable upstream
    /// costs one timeout per half-minute rather than one per poll.
    pub limits_cache: Arc<RwLock<std::collections::HashMap<String, (i64, Result<serde_json::Value, String>)>>>,
    /// Cache of the sell-side earnings summary the server settles, keyed by
    /// period → (fetched_at unix secs, the summary, or `None` if the server
    /// could not be reached). The tray polls this every few seconds and the
    /// ledger only moves at settlement, so one request per half-minute is
    /// enough; failures are cached too, so being signed out or offline costs a
    /// timeout at that same rate rather than one per poll.
    pub sold_cache: Arc<RwLock<std::collections::HashMap<String, (i64, Option<serde_json::Value>)>>>,
    /// What the signed-in account may connect, as the server last answered
    /// (`GET /api/v1/me/capabilities`). See `commands::accounts::capabilities`.
    pub capabilities: CapabilityCache,
    /// In-flight browser OAuth flows: flow_id → status. Entries are removed
    /// when the frontend collects a terminal result.
    pub oauth_flows: Arc<RwLock<HashMap<String, FlowStatus>>>,
    /// The pasted-code entrance to those flows: flow_id → submitter. Only
    /// provider logins with a loopback callback have one, and only until the
    /// flow ends — a browser on another machine cannot reach that callback, so
    /// the user hands the code over through `oauth_submit_code` instead.
    pub oauth_submitters: Arc<RwLock<HashMap<String, crate::oauth::CodeSubmitter>>>,
    /// Lane state changes posted from the executor's hot path (which holds the
    /// pool's sync lock and cannot await), drained by `spawn_lane_loop`.
    pub lane_tx: crate::publisher::LaneSender,
    /// Parked until the daemon starts its background tasks; see `take_lane_rx`.
    lane_rx: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<crate::publisher::LaneEvent>>>,
}

impl AppState {
    /// Claim the lane-event receiver. Returns None after the first call — there
    /// is exactly one drain loop.
    pub fn take_lane_rx(&self) -> Option<tokio::sync::mpsc::UnboundedReceiver<crate::publisher::LaneEvent>> {
        self.lane_rx.lock().ok()?.take()
    }

    pub fn device_id(&self) -> String {
        self.device_id.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn identity(&self) -> Arc<DeviceIdentity> {
        self.identity.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Give this installation a new identity. The publisher lifecycle lock
    /// must be held so a publisher cannot capture the identity mid-rotation.
    pub(crate) async fn rotate_device_identity(&self) -> anyhow::Result<(String, String)> {
        let _sync = self.client_identity_sync.lock().await;
        let previous = self.device_id();
        let id = format!("dev-{}", uuid::Uuid::new_v4().simple());
        let identity = DeviceIdentity::generate();
        // Stage the new seed alongside the current one. On restart the SQLite
        // ID decides which seed to load, even if the process died mid-rotation.
        keychain::stage_device_seed(&self.identity().seed_b64(), &id, &identity.seed_b64())?;
        self.store.replace_device_id(&id).await?;
        *self.identity.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(identity);
        *self.device_id.write().unwrap_or_else(|e| e.into_inner()) = id.clone();
        if let Err(e) = keychain::finish_device_seed(&id) {
            tracing::warn!("could not finalize the device seed; the staged seed remains usable: {e}");
        }
        Ok((previous, id))
    }
}

/// Settings key: the asale user (`sub` of the access token) this device was
/// last registered under. A registration under another user is a re-bind and
/// carries the old key's signature (M1).
pub const DEVICE_OWNER_SETTING: &str = "device_owner";

impl AppState {
    pub async fn new() -> anyhow::Result<AppState> {
        let cfg = ClientConfig::default();
        // Fail fast rather than relaying the user's prompts and device token
        // over an unencrypted link to a remote host.
        cfg.validate()?;
        let dir = data_dir();
        std::fs::create_dir_all(&dir).ok();
        // H3: the store beside the secrets holds per-account state and the API
        // key origin; nothing in here is another local user's business.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let db_path = format!("{}/asale.db", dir);
        let store = Arc::new(LocalStore::open(&db_path).await?);
        crate::commands::load_proxy_pref(&store).await?;

        // Stable device id (persisted in settings).
        let device_id = match store.get_setting("device_id").await? {
            Some(id) => id,
            None => {
                let id = format!("dev-{}", uuid::Uuid::new_v4().simple());
                store.set_setting("device_id", &id).await?;
                id
            }
        };

        // Device signing identity: seed lives in the encrypted secret store (§10.6).
        let identity = Arc::new(load_or_create_identity(&device_id)?);

        // Seed the account pool from the store; kept fresh by the refresh loop
        // and rebuilt on every account change.
        // Before that, the Claude session ids this install has already
        // presented: an account that comes back with a new one has rotated in
        // the upstream's eyes, which is the whole thing `session` avoids.
        crate::session::warm(store.clone()).await;
        let pool = Arc::new(std::sync::Mutex::new(AccountPool::new(Strategy::RoundRobin)));
        crate::publisher::rebuild_pool(&store, &pool).await;

        // The receiver is parked here until the daemon's background tasks
        // start and `take_lane_rx` hands it to `spawn_lane_loop`.
        let (lane_tx, lane_rx) = tokio::sync::mpsc::unbounded_channel();

        Ok(AppState {
            cfg,
            store,
            asale_key: Arc::new(RwLock::new(None)),
            publisher: Arc::new(RwLock::new(None)),
            seller_module: tokio::sync::Mutex::new(Default::default()),
            publisher_lifecycle: tokio::sync::Mutex::new(()),
            publish_wakeup: tokio::sync::Notify::new(),
            client_identity_sync: tokio::sync::Mutex::new(()),
            upstream_proxy_settings: tokio::sync::Mutex::new(()),
            client_identity_wakeup: tokio::sync::Notify::new(),
            certification_wakeup: Arc::new(tokio::sync::Notify::new()),
            client_identity_ip: RwLock::new(None),
            refresh_task: Arc::new(RwLock::new(None)),
            identity: std::sync::RwLock::new(identity),
            device_id: std::sync::RwLock::new(device_id),
            pool,
            recovery_checks: std::sync::Mutex::new(HashMap::new()),
            limits_cache: Arc::new(RwLock::new(std::collections::HashMap::new())),
            sold_cache: Arc::new(RwLock::new(std::collections::HashMap::new())),
            capabilities: Arc::new(RwLock::new(None)),
            oauth_flows: Arc::new(RwLock::new(HashMap::new())),
            oauth_submitters: Arc::new(RwLock::new(HashMap::new())),
            lane_tx,
            lane_rx: std::sync::Mutex::new(Some(lane_rx)),
        })
    }
}

/// Load the device Ed25519 seed from the encrypted secret store, generating +
/// persisting one on first run.
fn load_or_create_identity(device_id: &str) -> anyhow::Result<DeviceIdentity> {
    if let Some(seed) = keychain::device_seed(device_id)? {
        if let Ok(id) = DeviceIdentity::from_seed_b64(&seed) {
            return Ok(id);
        }
    }
    let id = DeviceIdentity::generate();
    keychain::set(keychain::DEVICE_SEED, &id.seed_b64())?;
    Ok(id)
}

/// The app data dir — `$ASALE_DATA_DIR` if set, else `~/.asale` (matches the
/// keychain module and the SQLite store).
///
/// `$HOME` is not the only spelling of "home": Windows sets `USERPROFILE` and
/// leaves `HOME` unset in PowerShell, cmd, and anything launched from Explorer
/// or a shortcut. Falling straight through to a *relative* `.asale` meant the
/// same installation silently kept two states — the real one under the user's
/// profile, and an empty one beside whatever directory the app happened to be
/// launched from, with its own device id, its own `daemon.token` and no
/// accounts. That reads exactly like data loss. The relative path stays as the
/// last resort, for a platform that offers neither variable.
pub fn data_dir() -> String {
    if let Ok(d) = std::env::var("ASALE_DATA_DIR") {
        return d;
    }
    match home_dir() {
        Some(home) => format!("{}/.asale", home.display()),
        None => ".asale".to_string(),
    }
}

/// The user's home directory, however this platform spells it.
///
/// Every path the daemon derives from "home" must come through here: the
/// secret store, the tools' own config files (`~/.claude`, `~/.codex`,
/// `~/.openclaw`), the generated codex catalog and the CLI account scan. They
/// used to read `$HOME` each on their own and fall back to `"."`, which on
/// Windows — where `HOME` is set only by unix-ish toolchains (git-bash, msys)
/// and absent in PowerShell, cmd and anything launched from Explorer — put
/// them under the *current working directory* while the SQLite store went to
/// the real profile. One installation, two half-states: accounts listed as
/// available whose tokens "did not exist", and a buy switch that wrote
/// `.\.claude\settings.json` where no CLI would ever read it (and could then
/// only be turned off again from the same directory it was turned on in).
///
/// `None` means the platform offers no spelling at all; callers keep their own
/// relative last resort for that case.
pub fn home_dir() -> Option<std::path::PathBuf> {
    for var in ["HOME", "USERPROFILE"] {
        match std::env::var(var) {
            Ok(home) if !home.trim().is_empty() => return Some(std::path::PathBuf::from(home)),
            _ => continue,
        }
    }
    // Windows also splits the profile path across two variables; join them
    // rather than writing state next to the executable.
    if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
        if !drive.trim().is_empty() && !path.trim().is_empty() {
            return Some(std::path::PathBuf::from(format!("{drive}{path}")));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_catalog::HOME_LOCK;
    use std::path::PathBuf;

    /// Swap the three variables that spell "home", run `f`, put them back
    /// whatever it does. Restoring before asserting keeps one failure from
    /// leaking a fake profile into every test that runs after it.
    fn with_home_vars<T>(home: Option<&str>, profile: Option<&str>, f: impl FnOnce() -> T) -> T {
        let _g = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Clearing `$ASALE_DATA_DIR` is exactly the interference the data-dir
        // lock exists to prevent: a keychain test holding it would otherwise
        // lose its sandbox mid-run and write to the real profile.
        let _d = crate::testenv::lock_data_dir();
        let saved: Vec<(&str, Option<String>)> = ["HOME", "USERPROFILE", "ASALE_DATA_DIR"]
            .iter()
            .map(|k| (*k, std::env::var(k).ok()))
            .collect();

        std::env::remove_var("ASALE_DATA_DIR");
        for (key, val) in [("HOME", home), ("USERPROFILE", profile)] {
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
        let out = f();
        for (key, val) in saved {
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
        out
    }

    /// A shell that does not set `HOME` — PowerShell, cmd, or anything launched
    /// from Explorer, i.e. how the packaged Windows client is actually started
    /// — must still resolve to the user's profile. The relative fallback put
    /// the secret store and the tools' configs next to whatever directory the
    /// app was launched from, so an account with a token on disk reported that
    /// it had none.
    #[test]
    fn no_home_var_still_finds_the_profile() {
        let (home, dir) = with_home_vars(None, Some("/probe/profile"), || (home_dir(), data_dir()));
        assert_eq!(home, Some(PathBuf::from("/probe/profile")));
        assert_eq!(dir, "/probe/profile/.asale");
    }

    /// `HOME` still wins where both exist: git-bash sets it deliberately, and
    /// every test that sandboxes itself by repointing it relies on that.
    #[test]
    fn home_var_wins_over_the_profile() {
        let home = with_home_vars(Some("/probe/home"), Some("/probe/profile"), home_dir);
        assert_eq!(home, Some(PathBuf::from("/probe/home")));
    }

    /// An empty value is not a home. Windows leaves `HOME=` behind often enough
    /// that treating it as one would reintroduce the split state.
    #[test]
    fn empty_home_var_falls_through() {
        let home = with_home_vars(Some("   "), Some("/probe/profile"), home_dir);
        assert_eq!(home, Some(PathBuf::from("/probe/profile")));
    }
}

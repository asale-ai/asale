//! wsrelay client (spec §9). Manages the publisher session: signed handshake,
//! supply declaration, heartbeat, inbound `http_request` dispatch → executor,
//! and — the core reliability guarantee — exponential-backoff reconnection with
//! supply re-declaration and `control` (kick/throttle) handling.

use crate::executor::{self, RecordSink, TokenProvider};
use crate::protocol::{self, ControlPayload, Envelope, HttpRequestPayload};
use crate::security::{DeviceIdentity, QuotaVerifier};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

/// Who this process is, as a certification challenge answer states it: the
/// pid, when the process started (unix ms) and the session id the gateway
/// gave the selling connection in its last `hello.ack`. The server compares
/// the session with the one it holds for the device, so an answer computed by
/// some other copy of the program — not the one serving trades — shows up.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub started_at_ms: i64,
    pub session_id: Option<String>,
}

static PROCESS_STARTED: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
static WS_SESSION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Record the process start time. Call first thing in `main`; a later first
/// call still works, it just stamps a later time.
pub fn mark_process_start() -> i64 {
    *PROCESS_STARTED.get_or_init(|| {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or_default()
    })
}

fn set_ws_session(id: Option<String>) {
    if let Ok(mut s) = WS_SESSION.lock() {
        *s = id;
    }
}

pub fn process_identity() -> ProcessIdentity {
    ProcessIdentity {
        pid: std::process::id(),
        started_at_ms: mark_process_start(),
        session_id: WS_SESSION.lock().ok().and_then(|s| s.clone()),
    }
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

/// Live connection state, surfaced to the UI (spec §2.2 events / §9.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnState {
    Offline,
    Connecting,
    Reconnecting,
    Online,
    Throttled,
    /// Server kicked this device; the loop stops and won't auto-reconnect.
    Kicked,
}

impl ConnState {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConnState::Offline => "offline",
            ConnState::Connecting => "connecting",
            ConnState::Reconnecting => "reconnecting",
            ConnState::Online => "online",
            ConnState::Throttled => "throttled",
            ConnState::Kicked => "kicked",
        }
    }
}

/// Connection parameters resolved fresh for each (re)connect so a rotated
/// `device_token` is picked up automatically.
pub struct WsConfig {
    pub gateway_ws_url: String,
    pub device_id: String,
    pub device_token: String,
}

/// Supplies the per-attempt connection config (registers/refreshes the device
/// token against the server). Implemented by the Tauri layer.
#[async_trait]
pub trait ConfigSource: Send + Sync {
    async fn ws_config(&self) -> anyhow::Result<WsConfig>;
}

/// Produces the current supply declaration (JSON array of `SupplyItem`), based
/// on imported accounts and their measured quota. Implemented by the Tauri layer.
#[async_trait]
pub trait SupplySource: Send + Sync {
    async fn declare_items(&self) -> serde_json::Value;
}

/// Notified when the gateway takes one of this device's lanes out of rotation.
///
/// The client normally notices trouble first and pauses the lane itself; this
/// fires when the gateway's own backstop trips instead, so the app can show the
/// operator the same "paused, resume when fixed" state rather than leaving them
/// to wonder why one model stopped earning.
pub trait LaneControl: Send + Sync {
    /// `lane` is the gateway's own name for it (`{device}|{provider}`), empty
    /// when the gateway predates the field.
    fn on_lane_pause(&self, model: &str, reason: &str, requires_user: bool, lane: &str, account_fingerprint: &str);
    /// The server has an executable challenge open for this device (an
    /// administrator re-challenged its certification). A hint to go and look
    /// now rather than on the next poll — the frame carries nothing to act on.
    fn on_certification_challenge(&self) {}
}

/// Everything the publisher session needs beyond the config.
pub struct PublisherDeps {
    pub identity: Arc<DeviceIdentity>,
    pub tokens: Arc<dyn TokenProvider>,
    pub supply: Arc<dyn SupplySource>,
    pub records: Option<Arc<dyn RecordSink>>,
    pub lanes: Option<Arc<dyn LaneControl>>,
    /// Verifier for the gateway's quota grants, built from the key pinned into
    /// this build. Resolved once, before any socket is opened — see
    /// [`PublisherDeps::with_pinned_quota_key`].
    pub quota: Arc<QuotaVerifier>,
    /// The pinned key in base64, kept so `hello.ack` can be checked against it.
    pub quota_pubkey: String,
}

impl PublisherDeps {
    /// Fill in `quota`/`quota_pubkey` from the key this build pins.
    ///
    /// Fails when nothing is pinned, and that failure is what keeps the device
    /// off the market: publishing without the ability to verify a grant means
    /// spending the user's own subscription on whatever any peer claiming to be
    /// the gateway asks for.
    pub fn with_pinned_quota_key(
        identity: Arc<DeviceIdentity>,
        tokens: Arc<dyn TokenProvider>,
        supply: Arc<dyn SupplySource>,
        records: Option<Arc<dyn RecordSink>>,
        lanes: Option<Arc<dyn LaneControl>>,
    ) -> anyhow::Result<PublisherDeps> {
        let quota = Arc::new(crate::security::pinned_quota_verifier()?);
        // Unwrap is sound only after the line above succeeded: a verifier
        // exists exactly when a key was pinned.
        let quota_pubkey = crate::security::pinned_quota_pubkey().unwrap_or_default();
        Ok(PublisherDeps { identity, tokens, supply, records, lanes, quota, quota_pubkey })
    }
}

/// Watch notifications may coalesce. Keep the work itself separately, grouped
/// by subscription. A reconnect consumes any pending work on the new session.
type PendingResumes = Arc<std::sync::Mutex<BTreeMap<(String, String), BTreeSet<String>>>>;

fn flush_resumes(pending: &PendingResumes, tx: &mpsc::UnboundedSender<Envelope>) -> bool {
    let mut batches = pending.lock().unwrap_or_else(|e| e.into_inner());
    while let Some(((provider, fingerprint), models)) = batches.first_key_value() {
        let frame = Envelope::new(protocol::T_ACCOUNT_RESUME, serde_json::json!({
            "provider": provider, "account_fingerprint": fingerprint, "models": models,
        }));
        if tx.send(frame).is_err() { return false; }
        batches.pop_first();
    }
    true
}

/// A running publisher. Drop or call `stop` to disconnect gracefully.
pub struct PublisherHandle {
    shutdown_tx: watch::Sender<bool>,
    state_rx: watch::Receiver<ConnState>,
    nudge_tx: watch::Sender<u64>,
    pending: PendingResumes,
}

impl PublisherHandle {
    /// Current connection state.
    pub fn state(&self) -> ConnState {
        *self.state_rx.borrow()
    }

    /// A receiver to observe state transitions.
    pub fn state_receiver(&self) -> watch::Receiver<ConnState> {
        self.state_rx.clone()
    }

    /// Re-declare supply now instead of waiting for the next periodic tick.
    ///
    /// Everything that changes what this device is willing to sell — an
    /// account's sell switch, a daily cap, a price floor, an exhausted quota —
    /// has to reach the market immediately. On the periodic cadence alone the
    /// gateway would keep dispatching against withdrawn capacity for up to a
    /// full interval.
    pub fn nudge(&self) {
        self.nudge_tx.send_modify(|n| *n += 1);
    }

    /// One operator action may restore many models. A missing account never
    /// grants permission to clear a different subscription's failure state.
    pub fn resume_account(&self, models: &[String], provider: &str, fingerprint: &str) {
        if !provider.is_empty() && !fingerprint.is_empty() && !models.is_empty() {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.entry((provider.to_owned(), fingerprint.to_owned())).or_default()
                .extend(models.iter().filter(|m| !m.is_empty()).cloned());
        }
        self.nudge();
    }

    /// Signal a graceful shutdown; the loop closes the socket and stops.
    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Drop for PublisherHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Compute the next backoff delay: exponential (double), capped, with jitter.
/// Jitter is subtractive (up to 20% off) so the result never exceeds `cap` —
/// avoids a thundering herd when a gateway restarts.
pub fn next_backoff(current: Duration, cap: Duration) -> Duration {
    let doubled = current.saturating_mul(2).min(cap);
    let millis = doubled.as_millis() as u64;
    let jitter = fastrand_jitter(millis / 5); // 0..=20% of the delay
    Duration::from_millis(millis.saturating_sub(jitter))
}

/// Next supply sequence number for this session.
fn next_seq(counter: &std::sync::atomic::AtomicU64) -> u64 {
    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

// Small dependency-free jitter using system nanos.
fn fastrand_jitter(range: u64) -> u64 {
    if range == 0 {
        return 0;
    }
    let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos() as u64;
    n % (range + 1)
}

const BACKOFF_START: Duration = Duration::from_secs(1);
const BACKOFF_CAP: Duration = Duration::from_secs(60);

/// Heartbeat cadence (spec §9.2). The gateway expires presence and supply on a
/// 90s clock, so this is also what keeps the device in the index.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// Periodic full supply re-declaration.
///
/// A fallback, not the mechanism: real changes arrive through `nudge()`. It
/// stays comfortably inside the gateway's presence TTL and inside the analytics
/// rollup's staleness window, so a device that is genuinely serving never
/// flickers out of either.
const SUPPLY_REFRESH: Duration = Duration::from_secs(60);

/// Force a reconnect after this long with no inbound bytes at all.
///
/// Bytes, not frames: a request with images in it is one frame of 20 MB and
/// more, and nothing else on the socket can arrive until it has. Judged by
/// frames, a link that needed 90 seconds for one was dropped at exactly the
/// point it was busiest, along with every other call in flight — and again on
/// reconnect, when the next such request came (2026-12-29).
///
/// The gateway pings every 15s and acks every heartbeat, so silence this long
/// means the link is gone. Waiting for the socket to report it can take many
/// minutes on a half-open connection (closed laptop, dropped VPN) — the whole
/// time this client believes it is online and selling, while the gateway has
/// long since expired its supply.
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// The gateway socket, noting when bytes last arrived on it.
struct Watched<S> {
    inner: S,
    last_read: LastRead,
}

type LastRead = Arc<std::sync::Mutex<tokio::time::Instant>>;

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        if buf.filled().len() > before {
            *self.last_read.lock().unwrap() = tokio::time::Instant::now();
        }
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// `connect_async_with_config`, over a socket whose reads can be watched.
async fn connect_watched(
    req: tokio_tungstenite::tungstenite::handshake::client::Request,
    config: tokio_tungstenite::tungstenite::protocol::WebSocketConfig,
) -> Result<
    (tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<Watched<TcpStream>>>, LastRead),
    tokio_tungstenite::tungstenite::Error,
> {
    let uri = req.uri();
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("wss") { 443 } else { 80 });
    let inner = TcpStream::connect(format!("{}:{port}", uri.host().unwrap_or_default())).await?;
    let last_read = Arc::new(std::sync::Mutex::new(tokio::time::Instant::now()));
    let socket = Watched { inner, last_read: last_read.clone() };
    let (ws, _) = tokio_tungstenite::client_async_tls_with_config(req, socket, Some(config), None).await?;
    Ok((ws, last_read))
}

/// How long a session asked to move waits for its in-flight calls before it
/// leaves anyway. At least the gateway's relay idle timeout (300s): a long
/// stream that is still producing must be allowed to finish here.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(300);
/// How often a draining session re-checks whether it is idle.
const DRAIN_POLL: Duration = Duration::from_millis(250);

/// The error frame a call receives when it lands on a session that is
/// draining for a node handover: retriable, and no fault of the lane.
fn refuse_while_draining(task_id: &str) -> Envelope {
    Envelope::with_id(
        task_id,
        protocol::T_ERROR,
        serde_json::json!({
            "id": task_id, "task_id": task_id, "code": protocol::codes::LANE_BUSY,
            "message": "publisher is migrating to another node", "detail": "", "retriable": true,
        }),
    )
}

/// Spawn the reconnecting publisher loop. Returns a handle immediately; the
/// session runs on the current tokio runtime.
pub fn spawn_publisher(cfg_src: Arc<dyn ConfigSource>, deps: PublisherDeps) -> PublisherHandle {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (state_tx, state_rx) = watch::channel(ConnState::Connecting);
    let (nudge_tx, nudge_rx) = watch::channel(0u64);
    let pending = PendingResumes::default();
    let handle = PublisherHandle { shutdown_tx, state_rx, nudge_tx, pending: pending.clone() };

    tokio::spawn(async move {
        run_loop(cfg_src, deps, shutdown_rx, state_tx, nudge_rx, pending).await;
    });

    handle
}

async fn run_loop(
    cfg_src: Arc<dyn ConfigSource>,
    deps: PublisherDeps,
    mut shutdown_rx: watch::Receiver<bool>,
    state_tx: watch::Sender<ConnState>,
    nudge_rx: watch::Receiver<u64>,
    pending: PendingResumes,
) {
    let mut backoff = BACKOFF_START;
    let mut first = true;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let _ = state_tx.send(if first { ConnState::Connecting } else { ConnState::Reconnecting });

        let cfg = match cfg_src.ws_config().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("ws config failed: {e}");
                if sleep_or_shutdown(&mut shutdown_rx, backoff).await {
                    break;
                }
                backoff = next_backoff(backoff, BACKOFF_CAP);
                continue;
            }
        };

        match run_session(&cfg, &deps, &mut shutdown_rx, &state_tx, &nudge_rx, &pending).await {
            SessionOutcome::Shutdown => break,
            SessionOutcome::Kicked => {
                // Terminal: kick disables auto-reconnect and stays visible.
                let _ = state_tx.send(ConnState::Kicked);
                return;
            }
            SessionOutcome::Migrate => {
                // No sleep and no backoff growth: this was a planned handover,
                // not a fault, and the replacement node is already accepting.
                let _ = state_tx.send(ConnState::Reconnecting);
                backoff = BACKOFF_START;
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            SessionOutcome::Closed { was_online } => {
                if was_online {
                    backoff = BACKOFF_START; // healthy session → reset backoff.
                }
                if sleep_or_shutdown(&mut shutdown_rx, backoff).await {
                    break;
                }
                backoff = next_backoff(backoff, BACKOFF_CAP);
            }
        }
        first = false;
    }

    let _ = state_tx.send(ConnState::Offline);
}

enum SessionOutcome {
    Shutdown,
    Kicked,
    /// The node asked us to move. Reconnect immediately: waiting out a backoff
    /// would take this device off the market for no reason, and the whole point
    /// of the notice is that another node is already there to take it.
    Migrate,
    Closed { was_online: bool },
}

/// Await `dur`, returning true if a shutdown was requested meanwhile.
async fn sleep_or_shutdown(shutdown_rx: &mut watch::Receiver<bool>, dur: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(dur) => *shutdown_rx.borrow(),
        _ = shutdown_rx.changed() => *shutdown_rx.borrow(),
    }
}

/// Dig the required version out of a 426 body.
///
/// The gateway sends `{"error":{"key":…,"params":{"min":"0.4.0",…}}}`. Falling
/// back to an empty string is fine — the UI then says "an update is required"
/// without naming a version, which is still the actionable half of the message.
fn min_version_from_body(body: Option<&[u8]>) -> String {
    body.and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
        .and_then(|v| v["error"]["params"]["min"].as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The gateway this client intends to reach, as it will appear in the signed
/// handshake: the host of the WS URL, without port or path.
///
/// The gateway compares it against its own configured identity, so a signature
/// produced for one gateway cannot be forwarded to another and reused there.
pub fn gateway_audience(ws_url: &str) -> String {
    let after_scheme = ws_url.split_once("://").map(|(_, r)| r).unwrap_or(ws_url);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    match authority.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map(|(h, _)| h).unwrap_or(rest).to_string(),
        None => authority.split_once(':').map(|(h, _)| h).unwrap_or(authority).to_string(),
    }
}

/// The `http(s)://` origin serving [`protocol::WS_CHALLENGE_PATH`], derived
/// from the WS URL so there is nothing extra to configure.
fn challenge_url(ws_url: &str) -> String {
    let http = if let Some(rest) = ws_url.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = ws_url.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        ws_url.to_string()
    };
    // Drop the WS path (`/v1/ws`) and hang the challenge path off the origin.
    let origin = match http.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
            format!("{scheme}://{authority}")
        }
        None => http,
    };
    format!("{origin}{}", protocol::WS_CHALLENGE_PATH)
}

/// Ask the gateway for a single-use handshake challenge.
async fn fetch_challenge(ws_url: &str) -> anyhow::Result<String> {
    let url = challenge_url(ws_url);
    let resp = crate::http::plain()
        .get(&url)
        .timeout(Duration::from_secs(10))
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("{url} returned {}", resp.status());
    }
    let body: serde_json::Value = resp.json().await?;
    let challenge = body
        .get("challenge")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("{url} returned no challenge"))?;
    Ok(challenge.to_string())
}

/// Run one connected session until the socket closes, a control kick arrives, or
/// shutdown is requested.
async fn run_session(
    cfg: &WsConfig,
    deps: &PublisherDeps,
    shutdown_rx: &mut watch::Receiver<bool>,
    state_tx: &watch::Sender<ConnState>,
    nudge_rx: &watch::Receiver<u64>,
    pending: &PendingResumes,
) -> SessionOutcome {
    // One-shot challenge from the gateway we are about to open a socket to.
    // Signing it (and the gateway's own name) is what makes a captured
    // handshake worthless: it cannot be replayed here, and it cannot be
    // forwarded to a different gateway.
    let audience = gateway_audience(&cfg.gateway_ws_url);
    let challenge = match fetch_challenge(&cfg.gateway_ws_url).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("could not obtain a handshake challenge: {e}");
            return SessionOutcome::Closed { was_online: false };
        }
    };

    let ts = now_ms();
    let nonce = uuid::Uuid::new_v4().to_string();
    let sig = deps.identity.sign_handshake(&cfg.device_id, ts, &nonce, &audience, &challenge);

    let mut req = match cfg.gateway_ws_url.clone().into_client_request() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("bad ws url: {e}");
            return SessionOutcome::Closed { was_online: false };
        }
    };
    {
        let h = req.headers_mut();
        let set = |h: &mut tokio_tungstenite::tungstenite::http::HeaderMap, k: &'static str, v: String| {
            if let Ok(val) = v.parse() {
                h.insert(k, val);
            }
        };
        set(h, "authorization", format!("Bearer {}", cfg.device_token));
        set(h, protocol::H_DEVICE, cfg.device_id.clone());
        set(h, protocol::H_TS, ts.to_string());
        set(h, protocol::H_NONCE, nonce.clone());
        set(h, protocol::H_SIG, sig);
        set(h, protocol::H_AUDIENCE, audience.clone());
        set(h, protocol::H_CHALLENGE, challenge.clone());
        // The upgrade request carries no `User-Agent`, so this header is the
        // only thing that tells the gateway which build is asking to publish —
        // and therefore the only way it can refuse an outdated seller before the
        // socket exists.
        set(h, protocol::H_CLIENT_VERSION, crate::http::VERSION.to_string());
    }

    // Raise the frame/message ceiling to what the gateway advertises. Left at
    // the tungstenite defaults (16 MiB per frame), a prompt with large inlined
    // attachments arrives as one oversized `http_request` frame, and the
    // resulting protocol error drops the session — taking every other in-flight
    // task on this socket with it.
    let ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
        max_message_size: Some(protocol::MAX_FRAME_BYTES),
        max_frame_size: Some(protocol::MAX_FRAME_BYTES),
        ..Default::default()
    };
    let (ws, last_read) = match connect_watched(req, ws_config).await {
        Ok(connected) => connected,
        Err(e) => {
            // 426 is the platform saying this build is too old to sell. It is
            // not a transport failure and reconnecting will never fix it, so it
            // is recorded for the UI instead of just being logged — the seller's
            // only symptom otherwise is a publisher that silently never comes
            // online.
            if let tokio_tungstenite::tungstenite::Error::Http(resp) = &e {
                if resp.status() == tokio_tungstenite::tungstenite::http::StatusCode::UPGRADE_REQUIRED {
                    crate::upgrade::record(&min_version_from_body(resp.body().as_deref()), "sell");
                    return SessionOutcome::Closed { was_online: false };
                }
            }
            tracing::warn!("ws connect failed: {e}");
            return SessionOutcome::Closed { was_online: false };
        }
    };
    // Reaching this point is the proof that the build is acceptable again.
    crate::upgrade::clear();
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Envelope>();

    // Hello + supply declaration up front.
    //
    // The hello carries the device id and nothing else. It used to also send
    // the app version and `std::env::consts::OS`; the gateway has no arm for
    // `hello` at all (it authenticates the device from the handshake headers
    // and drops the frame), so those two fields were telemetry that no one
    // read — and a client that ships them cannot honestly say it doesn't
    // profile the machine it runs on. Anything the gateway genuinely needs
    // about this device arrives signed, in the handshake.
    //
    // Every declaration is a full snapshot of what this device currently
    // offers, stamped with a per-session sequence so the gateway can drop one
    // that arrives out of order (a nudge and a periodic tick can overlap) and
    // withdraw whatever is missing from the newest one.
    let seq = Arc::new(std::sync::atomic::AtomicU64::new(1));
    let _ = out_tx.send(Envelope::new(
        protocol::T_HELLO,
        serde_json::json!({"device_id": cfg.device_id, "request_zstd": asale_protocol::compression::enabled()}),
    ));
    let items = deps.supply.declare_items().await;
    let _ = out_tx.send(Envelope::new(
        protocol::T_SUPPLY_DECLARE,
        serde_json::json!({"items": items, "seq": next_seq(&seq)}),
    ));

    // Write loop.
    let writer = tokio::spawn(async move {
        while let Some(env) = out_rx.recv().await {
            if let Ok(txt) = serde_json::to_string(&env) {
                if ws_tx.send(Message::Text(txt)).await.is_err() {
                    break;
                }
            }
        }
        let _ = ws_tx.send(Message::Close(None)).await;
    });

    // Heartbeat loop (spec §9.2).
    let hb_tx = out_tx.clone();
    let heartbeat = tokio::spawn(async move {
        let mut tick = tokio::time::interval(HEARTBEAT_INTERVAL);
        loop {
            tick.tick().await;
            if hb_tx.send(Envelope::new(protocol::T_HEARTBEAT, serde_json::json!({"ts": now_ms()}))).is_err() {
                break;
            }
        }
    });

    // Supply re-declaration: on demand (`nudge`) for real changes, periodically
    // for quota drift (spec §5.1).
    let supply = deps.supply.clone();
    let supply_tx = out_tx.clone();
    let supply_seq = seq.clone();
    let mut nudge = nudge_rx.clone();
    nudge.borrow_and_update(); // a nudge from before this session is not ours
    let pending = pending.clone();
    let supply_refresh = tokio::spawn(async move {
        let mut tick = tokio::time::interval(SUPPLY_REFRESH);
        tick.tick().await; // skip immediate tick (already declared above)
        if !flush_resumes(&pending, &supply_tx) { return; }
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                changed = nudge.changed() => {
                    if changed.is_err() {
                        break; // the handle is gone; the session is ending
                    }
                }
            }
            if !flush_resumes(&pending, &supply_tx) { break; }
            let items = supply.declare_items().await;
            let payload = serde_json::json!({"items": items, "seq": next_seq(&supply_seq)});
            if supply_tx.send(Envelope::new(protocol::T_SUPPLY_UPDATE, payload)).is_err() {
                break;
            }
        }
    });

    // Cancel handles for the calls this session is currently serving, so a
    // `task.cancel` can reach the one task it names. Dropped with the session,
    // which cancels whatever is still running — correct, because a task whose
    // socket is gone has no way to deliver its answer, and continuing to generate
    // one only spends the user's own subscription quota.
    let in_flight: InFlight = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut was_online = false;
    // The key this build pins, resolved before the socket was opened. The
    // gateway's own `quota_pubkey` is compared against it below but never
    // replaces it: a key learned from the connection it is meant to vouch for
    // protects against nothing.
    let quota = deps.quota.clone();
    let outcome;
    // P0-4: set when the node asked us to move. Nothing new is accepted, the
    // calls already running finish here, and only then is the socket dropped —
    // the replacement session would otherwise kick this one and the gateway
    // would fail every task still in flight on it.
    let mut draining: Option<tokio::time::Instant> = None;

    loop {
        if let Some(deadline) = draining {
            let idle = in_flight.lock().unwrap().is_empty();
            if idle || tokio::time::Instant::now() >= deadline {
                if !idle {
                    tracing::warn!("drain timed out with calls still in flight; migrating anyway");
                }
                outcome = SessionOutcome::Migrate;
                break;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(DRAIN_POLL), if draining.is_some() => {}
            changed = shutdown_rx.changed() => {
                if changed.is_ok() && *shutdown_rx.borrow() {
                    outcome = SessionOutcome::Shutdown;
                    break;
                }
            }
            msg = tokio::time::timeout(IDLE_TIMEOUT, ws_rx.next()) => {
                let msg = match msg {
                    Ok(m) => m,
                    // No complete frame, but one is on its way.
                    Err(_) if last_read.lock().unwrap().elapsed() < IDLE_TIMEOUT => continue,
                    Err(_) => {
                        // Nothing inbound for a full timeout: the socket is
                        // alive only as far as this end can tell. Drop it and
                        // reconnect rather than sit here believing we are
                        // still on the market.
                        tracing::warn!("nothing from the gateway for {IDLE_TIMEOUT:?}; reconnecting");
                        outcome = SessionOutcome::Closed { was_online };
                        break;
                    }
                };
                // Normalize negotiated binary requests before ordinary signature verification.
                let msg = match msg {
                    Some(Ok(Message::Binary(wire))) => {
                        match asale_protocol::compression::decode(&wire, protocol::MAX_FRAME_BYTES)
                            .and_then(|raw| String::from_utf8(raw).ok()) {
                            Some(txt) => Some(Ok(Message::Text(txt))),
                            None => {
                                tracing::warn!("invalid compressed relay request");
                                outcome = SessionOutcome::Closed { was_online };
                                break;
                            }
                        }
                    }
                    other => other,
                };
                match msg {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(env) = serde_json::from_str::<Envelope>(&txt) {
                            match env.msg_type.as_str() {
                                protocol::T_HELLO_ACK => {
                                    // A gateway offering a key other than the
                                    // pinned one is either misconfigured or not
                                    // the gateway at all. Either way this
                                    // session is not one to serve work on.
                                    let offered = env
                                        .payload
                                        .get("quota_pubkey")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or_default();
                                    if !offered.is_empty() && offered != deps.quota_pubkey {
                                        tracing::error!(
                                            "gateway offered a quota public key this build does not trust — \
                                             refusing to serve on this connection"
                                        );
                                        outcome = SessionOutcome::Kicked;
                                        break;
                                    }
                                    was_online = true;
                                    set_ws_session(
                                        env.payload.get("session_id").and_then(|v| v.as_str()).map(str::to_owned),
                                    );
                                    // Warm the Claude Code version before the
                                    // first call needs it: a cold cache would
                                    // otherwise spend that call on the version
                                    // baked into this build.
                                    let _ = crate::executor::claude_code_version();
                                    let _ = state_tx.send(ConnState::Online);
                                }
                                protocol::T_HTTP_REQUEST | asale_protocol::frame::T_LANE_RECOVERY => {
                                    if let Ok(reqp) = serde_json::from_value::<HttpRequestPayload>(env.payload) {
                                        let recovery = env.msg_type == asale_protocol::frame::T_LANE_RECOVERY;
                                        if recovery != reqp.task_id.starts_with(asale_protocol::frame::LANE_RECOVERY_TASK_PREFIX) {
                                            continue;
                                        }
                                        if draining.is_some() {
                                            // Retriable and not a lane fault: the
                                            // gateway places it with somebody else.
                                            let _ = out_tx.send(refuse_while_draining(&reqp.task_id));
                                        } else {
                                            spawn_execute(deps, reqp, &out_tx, quota.clone(), &in_flight);
                                        }
                                    }
                                }
                                protocol::T_CONTROL => {
                                    if let Ok(ctrl) = serde_json::from_value::<ControlPayload>(env.payload.clone()) {
                                        match handle_control(&ctrl, state_tx, deps.lanes.as_deref(), &in_flight) {
                                            ControlResult::Kick => { outcome = SessionOutcome::Kicked; break; }
                                            ControlResult::Reconnect => {
                                                if draining.is_none() {
                                                    let n = in_flight.lock().unwrap().len();
                                                    tracing::info!(in_flight = n, "draining before migrating to another node");
                                                    draining = Some(tokio::time::Instant::now() + DRAIN_TIMEOUT);
                                                }
                                            }
                                            ControlResult::Continue => {}
                                        }
                                    }
                                }
                                protocol::T_PING => {
                                    let _ = out_tx.send(Envelope::new(protocol::T_PONG, serde_json::json!({"ts": now_ms()})));
                                }
                                // price.update / settle.notify / heartbeat.ack are
                                // consumed here; the Tauri layer observes via state.
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        // tungstenite auto-pongs, but forward explicit app pings too.
                        let _ = out_tx.send(Envelope::new(protocol::T_PONG, serde_json::json!({"echo_len": p.len()})));
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        outcome = SessionOutcome::Closed { was_online };
                        break;
                    }
                    Some(Err(e)) => {
                        tracing::warn!("ws read error: {e}");
                        outcome = SessionOutcome::Closed { was_online };
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    // Teardown. Dropping the cancel handles stops whatever is still being
    // generated: this socket was the only route back to the consumer, and the
    // gateway has already handed those tasks to another candidate (its
    // `fail_device_tasks`), so every further token would come out of the user's
    // subscription for an answer that can no longer be delivered or paid for.
    in_flight.lock().unwrap().clear();
    heartbeat.abort();
    supply_refresh.abort();
    drop(out_tx); // closes the write loop → sends Close frame.
    let _ = writer.await;
    outcome
}

/// Cancel handles for the calls a session is serving, keyed by task id.
///
/// Shared with the spawned tasks so each removes its own entry when it finishes —
/// a session serving thousands of calls would otherwise accumulate one dead
/// handle per call for as long as it stays connected.
type InFlight = Arc<std::sync::Mutex<std::collections::HashMap<String, tokio::sync::oneshot::Sender<()>>>>;

fn spawn_execute(
    deps: &PublisherDeps,
    req: HttpRequestPayload,
    out: &mpsc::UnboundedSender<Envelope>,
    quota: Arc<QuotaVerifier>,
    in_flight: &InFlight,
) {
    let http = crate::http::upstream();
    let tokens = deps.tokens.clone();
    let records = deps.records.clone();
    let out = out.clone();
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    let task_id = req.task_id.clone();
    in_flight.lock().unwrap().insert(task_id.clone(), cancel_tx);
    let tracker = in_flight.clone();
    tokio::spawn(async move {
        executor::execute(&http, tokens.as_ref(), req, &out, records.as_deref(), &quota, cancel_rx).await;
        tracker.lock().unwrap().remove(&task_id);
    });
}

enum ControlResult {
    Kick,
    /// The gateway node holding this socket is being replaced. End the session
    /// and reconnect at once — a different node will pick it up.
    Reconnect,
    Continue,
}

/// Whether this lane's "not verified" notice has been said recently enough to
/// leave out.
///
/// A repeating condition reported on a repeating frame needs a rate limit
/// somewhere, and it belongs here rather than in whoever reads the log. One
/// line an hour per model is enough to answer "why is nothing selling" for an
/// operator who comes looking; more than that only buries the answer.
fn unverified_worth_saying(model: &str) -> bool {
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;
    const QUIET: Duration = Duration::from_secs(3600);
    static SAID: OnceLock<Mutex<std::collections::HashMap<String, Instant>>> = OnceLock::new();
    let mut said = match SAID.get_or_init(Default::default).lock() {
        Ok(g) => g,
        // A poisoned lock here is not worth losing the message over.
        Err(p) => p.into_inner(),
    };
    let now = Instant::now();
    match said.get(model) {
        Some(at) if now.duration_since(*at) < QUIET => false,
        _ => {
            said.insert(model.to_string(), now);
            true
        }
    }
}

fn handle_control(
    ctrl: &ControlPayload,
    state_tx: &watch::Sender<ConnState>,
    lanes: Option<&dyn LaneControl>,
    in_flight: &InFlight,
) -> ControlResult {
    match ctrl.action.as_str() {
        // The buyer stopped reading. Dropping the handle cancels that task's
        // upstream call (see `executor::execute`), which is the whole point:
        // whatever it generates from here is this device's own subscription quota
        // spent on an answer nobody will read, and the gateway bills only what
        // reached it before the buyer left, so it would not be paid for either.
        //
        // A task id we do not know is ordinary, not an error: it finished a moment
        // before the frame arrived.
        "task.cancel" => {
            match in_flight.lock().unwrap().remove(&ctrl.task_id) {
                Some(cancel) => {
                    drop(cancel);
                    tracing::info!(task = %ctrl.task_id, "gateway canceled a task: {}", ctrl.reason);
                }
                None => tracing::debug!(task = %ctrl.task_id, "cancel for a task that already ended"),
            }
            ControlResult::Continue
        }
        // Older clients ignore account.pause instead of treating it as a
        // legacy device-wide lane.pause and suspending their whole pool.
        "account.pause" if ctrl.account_fingerprint.is_empty() => ControlResult::Continue,
        "lane.pause" | "account.pause" => {
            tracing::warn!(model = %ctrl.model, "gateway paused a lane: {}", ctrl.reason);
            if let Some(l) = lanes {
                l.on_lane_pause(&ctrl.model, &ctrl.reason, ctrl.resume_requires_user, &ctrl.lane, &ctrl.account_fingerprint);
            }
            ControlResult::Continue
        }
        // Reputation standing, reported on every supply declaration. Recorded
        // rather than acted on: nothing the client can do about it, but a seller
        // getting no traffic deserves to see the reason without being told to
        // read a server log.
        "seller.status" => {
            crate::seller_status::record(ctrl.score, ctrl.min_score);
            ControlResult::Continue
        }
        // Lanes in the last declaration were dropped: they belong to a
        // credential family this account has not been granted. Named for the
        // one family this used to be about; it now covers every family the
        // server hands out (`GET /api/v1/me/capabilities`).
        //
        // Recorded rather than acted on — the daemon asks that endpoint itself
        // and is the one that removes the accounts, and it must keep that
        // decision to itself: a frame is not proof of who sent it, and the
        // action it would trigger deletes keys. What this is for is the log, so
        // "my endpoint stopped selling" has an answer in `asaled`'s own output
        // instead of only in the gateway's.
        "custom.forbidden" => {
            tracing::warn!("gateway refused lanes this account is not entitled to: {}", ctrl.reason);
            ControlResult::Continue
        }
        // This lane has not passed model verification, so buyers are not being
        // routed to it. Logged, never acted on — and the difference matters
        // more here than anywhere else in this match.
        //
        // Pausing the lane would be the obvious reaction and it would be a
        // deadlock: the platform verifies a lane by *buying* from it, so a lane
        // this client has taken out of service is one that can never clear the
        // verification keeping it out of service. The gateway keeps it
        // matchable on purpose and refuses buyers on its own side; the way out
        // is the seller running a verification from the sell page, which needs
        // this lane to still answer.
        //
        // The desktop window learns the same thing from `/me/lanes/verification`
        // and draws a badge from it. This exists for the headless install,
        // where "online, selling, earning nothing" would otherwise have no
        // explanation anywhere the operator can see.
        "lane.unverified" => {
            // Once an hour per model, not once per declaration. The gateway
            // sends this every time the lane is re-declared — every ~20s, for
            // every unverified lane on the account — so a machine with two
            // subscriptions connected turned `asaled`'s log into twenty
            // identical warnings a minute, which is the same as having no log:
            // the one line that would explain a real failure is already
            // scrolled off.
            if unverified_worth_saying(&ctrl.model) {
                tracing::warn!(model = %ctrl.model, "lane is not verified, so it is not being sold: {}", ctrl.reason);
            }
            ControlResult::Continue
        }
        // Only a nudge: the daemon fetches the challenge itself, over its own
        // authenticated API call, so a forged frame costs one extra poll.
        "certification.challenge" => {
            if let Some(l) = lanes {
                l.on_certification_challenge();
            }
            ControlResult::Continue
        }
        "kick" => {
            tracing::warn!("server kicked device: {}", ctrl.reason);
            ControlResult::Kick
        }
        // Deliberately *not* a kick. A kick is terminal — it stops the
        // reconnect loop and leaves the device offline until a human acts.
        // A node being replaced during a deploy wants the opposite: go away
        // and come straight back somewhere else.
        "reconnect" => {
            tracing::info!("gateway asked us to reconnect: {}", ctrl.reason);
            ControlResult::Reconnect
        }
        "throttle" => {
            tracing::info!("server throttle {}ms: {}", ctrl.throttle_ms, ctrl.reason);
            let _ = state_tx.send(ConnState::Throttled);
            ControlResult::Continue
        }
        "upgrade" => {
            tracing::info!("server requests client upgrade: {}", ctrl.reason);
            ControlResult::Continue
        }
        other => {
            tracing::debug!("unknown control action: {other}");
            ControlResult::Continue
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::SinkExt;
    use tokio::net::TcpListener;

    /// P0-4: a call that lands on a draining session goes back as a retriable
    /// `LANE_BUSY`, which the gateway hands to another seller without blaming
    /// this lane — and it names the task so the gateway can match it.
    #[test]
    fn a_call_refused_during_drain_is_retriable_and_not_a_lane_fault() {
        let env = refuse_while_draining("t-1");
        assert_eq!(env.msg_type, protocol::T_ERROR);
        assert_eq!(env.payload["task_id"], "t-1");
        assert_eq!(env.payload["code"], protocol::codes::LANE_BUSY);
        assert_eq!(env.payload["retriable"], true);
        assert!(protocol::is_retriable(protocol::codes::LANE_BUSY));
        assert!(DRAIN_TIMEOUT >= Duration::from_secs(300), "at least the gateway's relay idle timeout");
    }

    struct FixedConfig {
        url: String,
    }
    #[async_trait]
    impl ConfigSource for FixedConfig {
        async fn ws_config(&self) -> anyhow::Result<WsConfig> {
            Ok(WsConfig {
                gateway_ws_url: self.url.clone(),
                device_id: "dev-test".into(),
                device_token: "tok".into(),
            })
        }
    }

    struct FixedSupply;
    #[async_trait]
    impl SupplySource for FixedSupply {
        async fn declare_items(&self) -> serde_json::Value {
            serde_json::json!([{ "model": "claude-x", "provider": "claude", "window_remaining": 1000, "price_min": 10 }])
        }
    }

    struct NoTokens;
    impl TokenProvider for NoTokens {
        fn token_for(&self, _p: &str) -> Option<String> {
            None
        }
    }

    #[test]
    fn backoff_grows_and_caps() {
        let cap = Duration::from_secs(60);
        let mut d = Duration::from_secs(1);
        let mut seen_cap = false;
        for _ in 0..12 {
            d = next_backoff(d, cap);
            // Never exceeds cap + jitter headroom.
            assert!(d <= cap + Duration::from_secs(1));
            if d >= Duration::from_secs(48) {
                seen_cap = true;
            }
        }
        assert!(seen_cap, "backoff should climb toward the cap");
    }

    /// A frame still arriving counts as life; silence does not.
    #[tokio::test(start_paused = true)]
    async fn part_of_a_frame_keeps_the_session_alive() {
        use tokio::io::AsyncWriteExt;
        let (mut gateway, inner) = tokio::io::duplex(1024);
        let last_read: LastRead = Arc::new(std::sync::Mutex::new(tokio::time::Instant::now()));
        let socket = Watched { inner, last_read: last_read.clone() };
        let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            socket,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        // A 1000-byte text frame, of which ten bytes come every 20 seconds.
        gateway.write_all(&[0x81, 126, 0x03, 0xe8]).await.unwrap();
        for _ in 0..10 {
            assert!(tokio::time::timeout(Duration::from_secs(20), ws.next()).await.is_err(), "no whole frame yet");
            gateway.write_all(&[b'a'; 10]).await.unwrap();
        }
        assert!(tokio::time::timeout(IDLE_TIMEOUT / 2, ws.next()).await.is_err());
        assert!(last_read.lock().unwrap().elapsed() < IDLE_TIMEOUT, "200 seconds in, still alive");
        assert!(tokio::time::timeout(IDLE_TIMEOUT, ws.next()).await.is_err());
        assert!(last_read.lock().unwrap().elapsed() >= IDLE_TIMEOUT, "and dead once it stops");
    }

    /// Serve one plaintext `GET /v1/ws/challenge` on `listener`, then hand the
    /// next connection back for the WS upgrade.
    ///
    /// The client asks the gateway for a single-use challenge before it opens
    /// the socket, so every test gateway has to answer that first — which is
    /// the point: there is no code path that connects without one.
    async fn serve_challenge(listener: &TcpListener) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let n = sock.read(&mut buf).await.unwrap_or(0);
        assert!(
            String::from_utf8_lossy(&buf[..n]).contains(protocol::WS_CHALLENGE_PATH),
            "the client must fetch a challenge before connecting"
        );
        let body = r#"{"challenge":"test-challenge","expires_in":30}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = sock.write_all(resp.as_bytes()).await;
        let _ = sock.flush().await;
        let _ = sock.shutdown().await;
    }

    fn deps() -> PublisherDeps {
        let key = ed25519_dalek::SigningKey::from_bytes(&[3u8; 32]);
        let quota_pubkey = {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(key.verifying_key().to_bytes())
        };
        PublisherDeps {
            quota: Arc::new(QuotaVerifier::from_pubkey_b64(&quota_pubkey).unwrap()),
            quota_pubkey,
            identity: Arc::new(DeviceIdentity::generate()),
            tokens: Arc::new(NoTokens),
            supply: Arc::new(FixedSupply),
            records: None,
            lanes: None,
        }
    }

    /// A minimal WS server that accepts a connection, checks the auth headers are
    /// present, sends hello.ack, and asserts it receives hello + supply.declare.
    #[tokio::test]
    async fn handshake_declares_supply_and_goes_online() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (got_tx, got_rx) = tokio::sync::oneshot::channel::<Vec<String>>();

        tokio::spawn(async move {
            serve_challenge(&listener).await;
            let (stream, _) = listener.accept().await.unwrap();
            // Verify headers during the handshake callback.
            let mut saw_sig = false;
            let mut saw_device = false;
            let callback = |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                            resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                let h = req.headers();
                saw_sig = h.contains_key("x-asale-sig");
                saw_device = h.get("x-asale-device").and_then(|v| v.to_str().ok()) == Some("dev-test");
                Ok(resp)
            };
            let mut ws = tokio_tungstenite::accept_hdr_async(stream, callback).await.unwrap();
            assert!(saw_sig && saw_device, "auth headers must be present");

            // Send hello.ack so the client transitions to Online.
            let ack = Envelope::new(protocol::T_HELLO_ACK, serde_json::json!({"heartbeat_sec": 30}));
            ws.send(Message::Text(serde_json::to_string(&ack).unwrap())).await.unwrap();

            // Collect the first two inbound frame types (hello + supply.declare).
            let mut types = Vec::new();
            while types.len() < 2 {
                if let Some(Ok(Message::Text(t))) = ws.next().await {
                    if let Ok(env) = serde_json::from_str::<Envelope>(&t) {
                        types.push(env.msg_type);
                    }
                } else {
                    break;
                }
            }
            let _ = got_tx.send(types);
        });

        let cfg = Arc::new(FixedConfig { url: format!("ws://127.0.0.1:{port}/v1/ws") });
        let handle = spawn_publisher(cfg, deps());

        // Wait for Online.
        let mut rx = handle.state_receiver();
        let online = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if *rx.borrow() == ConnState::Online {
                    return true;
                }
                if rx.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(online, "client should reach Online after hello.ack");

        let types = tokio::time::timeout(Duration::from_secs(3), got_rx).await.unwrap().unwrap();
        assert!(types.contains(&protocol::T_HELLO.to_string()));
        assert!(types.contains(&protocol::T_SUPPLY_DECLARE.to_string()));

        handle.stop();
    }

    #[tokio::test]
    async fn subscription_check_coalesced_resumes_reach_the_gateway_separately() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            serve_challenge(&listener).await;
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let ack = Envelope::new(protocol::T_HELLO_ACK, serde_json::json!({}));
            ws.send(Message::Text(serde_json::to_string(&ack).unwrap())).await.unwrap();
            let mut resumes = Vec::new();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let frame: Envelope = serde_json::from_str(&text).unwrap();
                assert_ne!(frame.msg_type, protocol::T_SUPPLY_RESUME);
                if frame.msg_type == protocol::T_ACCOUNT_RESUME {
                    resumes.push(frame.payload);
                    if resumes.len() == 2 { break; }
                }
            }
            resumes
        });
        let cfg = Arc::new(FixedConfig { url: format!("ws://127.0.0.1:{port}/v1/ws") });
        let handle = spawn_publisher(cfg, deps());
        // All actions precede the first connection and share a single nudge.
        handle.resume_account(&["sonnet".into()], "claude", "1111111111111111");
        handle.resume_account(&["opus".into(), "sonnet".into()], "claude", "1111111111111111");
        handle.resume_account(&["opus".into()], "claude", "2222222222222222");
        handle.resume_account(&["other".into()], "claude", "");
        let resumes = tokio::time::timeout(Duration::from_secs(4), server).await.unwrap().unwrap();
        assert_eq!(resumes, vec![
            serde_json::json!({"provider":"claude", "account_fingerprint":"1111111111111111", "models":["opus","sonnet"]}),
            serde_json::json!({"provider":"claude", "account_fingerprint":"2222222222222222", "models":["opus"]}),
        ]);
        handle.stop();
    }

    /// A change to what this device sells has to reach the gateway now, not at
    /// the next periodic re-declaration — until it lands, the market keeps
    /// dispatching against capacity that has been withdrawn.
    #[tokio::test]
    async fn a_nudge_redeclares_supply_without_waiting_for_the_tick() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (got_tx, got_rx) = tokio::sync::oneshot::channel::<(String, u64)>();

        tokio::spawn(async move {
            serve_challenge(&listener).await;
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let ack = Envelope::new(protocol::T_HELLO_ACK, serde_json::json!({}));
            ws.send(Message::Text(serde_json::to_string(&ack).unwrap())).await.unwrap();

            let mut first_seq = 0;
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let Ok(env) = serde_json::from_str::<Envelope>(&t) else { continue };
                let seq = env.payload.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
                match env.msg_type.as_str() {
                    protocol::T_SUPPLY_DECLARE => first_seq = seq,
                    protocol::T_SUPPLY_UPDATE => {
                        assert!(seq > first_seq, "each snapshot carries a higher seq");
                        let _ = got_tx.send((env.msg_type, seq));
                        return;
                    }
                    _ => {}
                }
            }
        });

        let cfg = Arc::new(FixedConfig { url: format!("ws://127.0.0.1:{port}/v1/ws") });
        let handle = spawn_publisher(cfg, deps());
        let mut rx = handle.state_receiver();
        while *rx.borrow() != ConnState::Online {
            rx.changed().await.unwrap();
        }

        handle.nudge();
        let (kind, seq) = tokio::time::timeout(Duration::from_secs(3), got_rx)
            .await
            .expect("a nudge must re-declare long before the periodic tick")
            .unwrap();
        assert_eq!(kind, protocol::T_SUPPLY_UPDATE);
        assert!(seq >= 2);
        assert!(SUPPLY_REFRESH > Duration::from_secs(3), "otherwise the tick, not the nudge, could have sent it");
        handle.stop();
    }

    /// `task.cancel` has to reach the one call it names, and reach nothing else:
    /// a session serves many calls at once and cancelling the wrong one throws
    /// away an answer somebody is reading.
    #[tokio::test]
    async fn control_task_cancel_reaches_only_the_task_it_names() {
        let in_flight: InFlight = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let (doomed_tx, mut doomed) = tokio::sync::oneshot::channel::<()>();
        let (other_tx, mut other) = tokio::sync::oneshot::channel::<()>();
        in_flight.lock().unwrap().insert("t-doomed".to_string(), doomed_tx);
        in_flight.lock().unwrap().insert("t-other".to_string(), other_tx);

        let (state_tx, _state_rx) = watch::channel(ConnState::Online);
        let ctrl = ControlPayload {
            action: "task.cancel".into(),
            reason: "consumer_gone".into(),
            task_id: "t-doomed".into(),
            throttle_ms: 0,
            model: String::new(),
            resume_requires_user: false,
            lane: String::new(),
            account_fingerprint: String::new(),
            score: 0,
            min_score: 0,
        };
        assert!(matches!(
            handle_control(&ctrl, &state_tx, None, &in_flight),
            ControlResult::Continue
        ));

        // The named task's handle is dropped, which is what the executor reads as
        // a cancellation; the other one is untouched and still pending.
        assert!(doomed.try_recv().is_err(), "the cancelled task's sender is gone");
        assert!(matches!(other.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));
        assert_eq!(in_flight.lock().unwrap().len(), 1, "only the cancelled entry is removed");

        // A cancel for a call that already finished is ordinary, not an error.
        let stale = ControlPayload { task_id: "t-gone".into(), ..ctrl };
        assert!(matches!(
            handle_control(&stale, &state_tx, None, &in_flight),
            ControlResult::Continue
        ));
    }

    /// Records whether the gateway's control frames reached the lane board.
    struct SpyLanes(std::sync::Mutex<Vec<String>>);
    impl LaneControl for SpyLanes {
        fn on_lane_pause(&self, model: &str, reason: &str, _requires_user: bool, _lane: &str, _account_fingerprint: &str) {
            self.0.lock().unwrap().push(format!("{model}:{reason}"));
        }
    }

    /// An unverified lane must stay servable.
    ///
    /// The platform verifies a lane by buying from it, so anything that takes
    /// the lane out of service here takes away the only way it could ever
    /// clear. Pausing it is a deadlock, not a precaution: `pick_for_sale`
    /// refuses a paused lane, and the first request it would refuse is the
    /// verifier's own probe.
    ///
    /// This is a regression test for exactly that. The frame used to be
    /// `lane.pause`, `PauseReason::parse("unverified")` fell through to
    /// `Breaker`, and no lane on the platform could ever be verified.
    #[test]
    fn an_unverified_lane_is_reported_but_never_paused() {
        let in_flight: InFlight = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let (state_tx, _rx) = watch::channel(ConnState::Online);
        let lanes = SpyLanes(std::sync::Mutex::new(Vec::new()));
        let ctrl = ControlPayload {
            action: "lane.unverified".into(),
            reason: "not verified".into(),
            task_id: String::new(),
            throttle_ms: 0,
            model: "claude-opus-4-5".into(),
            resume_requires_user: false,
            lane: String::new(),
            account_fingerprint: String::new(),
            score: 0,
            min_score: 0,
        };
        assert!(matches!(
            handle_control(&ctrl, &state_tx, Some(&lanes), &in_flight),
            ControlResult::Continue
        ));
        assert!(
            lanes.0.lock().unwrap().is_empty(),
            "the lane board must not be touched — a paused lane can never be verified"
        );

        // The contrast: a real pause still reaches it.
        let paused = ControlPayload { action: "lane.pause".into(), ..ctrl };
        let _ = handle_control(&paused, &state_tx, Some(&lanes), &in_flight);
        let mut account = ControlPayload { action: "account.pause".into(), ..paused };
        let _ = handle_control(&account, &state_tx, Some(&lanes), &in_flight);
        assert_eq!(lanes.0.lock().unwrap().len(), 1);
        account.account_fingerprint = "1111111111111111".into();
        let _ = handle_control(&account, &state_tx, Some(&lanes), &in_flight);
        assert_eq!(lanes.0.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn control_kick_stops_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            serve_challenge(&listener).await;
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let ack = Envelope::new(protocol::T_HELLO_ACK, serde_json::json!({}));
            ws.send(Message::Text(serde_json::to_string(&ack).unwrap())).await.unwrap();
            let kick = Envelope::new(protocol::T_CONTROL, serde_json::json!({"action": "kick", "reason": "test"}));
            ws.send(Message::Text(serde_json::to_string(&kick).unwrap())).await.unwrap();
            // Keep the socket open a moment so the client processes the kick.
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let cfg = Arc::new(FixedConfig { url: format!("ws://127.0.0.1:{port}/v1/ws") });
        let handle = spawn_publisher(cfg, deps());
        let mut rx = handle.state_receiver();
        let kicked = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if *rx.borrow() == ConnState::Kicked {
                    return true;
                }
                if rx.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(kicked, "kick control should move to Kicked and stop the loop");
    }

    #[tokio::test]
    async fn control_reconnect_moves_the_session_instead_of_ending_it() {
        // The distinction that makes zero-downtime deploys possible. A gateway
        // node being replaced sends `reconnect`; if the client treated that as a
        // kick, every release would take the whole fleet of publishers off the
        // market until each user noticed and intervened.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (connects_tx, mut connects_rx) = tokio::sync::mpsc::unbounded_channel();

        tokio::spawn(async move {
            for attempt in 0..2u32 {
                serve_challenge(&listener).await;
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let ack = Envelope::new(protocol::T_HELLO_ACK, serde_json::json!({}));
                ws.send(Message::Text(serde_json::to_string(&ack).unwrap())).await.unwrap();
                let _ = connects_tx.send(attempt);
                if attempt == 0 {
                    let mv = Envelope::new(
                        protocol::T_CONTROL,
                        serde_json::json!({"action": "reconnect", "reason": "node draining"}),
                    );
                    ws.send(Message::Text(serde_json::to_string(&mv).unwrap())).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(200)).await;
                } else {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        });

        let cfg = Arc::new(FixedConfig { url: format!("ws://127.0.0.1:{port}/v1/ws") });
        let handle = spawn_publisher(cfg, deps());
        let mut rx = handle.state_receiver();

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), connects_rx.recv()).await.unwrap(),
            Some(0)
        );
        // The point of the test: it comes back, and quickly.
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), connects_rx.recv()).await
                .expect("a reconnect notice must not end the publisher loop"),
            Some(1)
        );
        let back = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match *rx.borrow() {
                    ConnState::Online => return true,
                    ConnState::Kicked | ConnState::Offline => return false,
                    _ => {}
                }
                if rx.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(back, "the device must be back online, not kicked or offline");
        handle.stop();
    }
}
